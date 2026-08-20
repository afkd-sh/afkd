//! Validate a [`Trigger`]'s generic settings into a typed [`GiteaConfig`], and the
//! provider-internal lifecycle vocabulary (ADR-0031).
//!
//! Pure: no I/O, no network. Each trigger factory calls [`issue_config`] /
//! [`pr_review_config`] once at construction, so a bad setting becomes a
//! configuration error (with a source line) before any poll. The two kinds share
//! one config struct where their keys overlap (`base_url`/`repo`/`org`/`token`/…)
//! and reject against different allow-lists. [`LifecycleAction`] is Gitea
//! vocabulary the core no longer owns (ADR-0006), parsed with the same
//! flatten-to-leaf approach `crates/trello` uses.
//!
//! [`Trigger`]: afkd_config::Trigger

use std::time::Duration;

use afkd_config::{DurationSpec, SettingsEntry, SettingsError, SettingsTree, SettingsValue};
use afkd_engine::run_ref::{self, RunRefFault};

/// A lifecycle action performed on an issue/PR at a moment in its life. The
/// settings parser flattens an `on_*` block into a flat, ordered list of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAction {
    /// Assign the issue/PR to the bot (the PAT's own user).
    AssignMe,
    /// Clear the issue/PR's assignees (release for a human).
    Unassign,
    /// Add a named label.
    LabelAdd(String),
    /// Remove a named label (resolved to its id before the by-id delete).
    LabelRemove(String),
    /// Close the issue (state → `closed`).
    Close,
    /// Post a literal comment on the issue/PR.
    Comment(String),
}

/// Whose comment counts as a reply on the issue trigger's `discuss_with` tail
/// gate. Unlike Trello's member refs these are plain Gitea **logins** — a comment
/// author *is* a login string, so nothing resolves over the network and there is no
/// `self` operand: the bot's own login is struck from the list at gate time however
/// it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscussWith {
    /// The reserved sole operand `anyone`: any author but the bot itself.
    Anyone,
    /// Only these logins count as a reply (the bot's own never does).
    Logins(Vec<String>),
}

/// A validated Gitea trigger configuration, parsed from the generic settings tree
/// the grammar built for the `trigger gitea { … }` / `trigger gitea_pr_review { … }`
/// block. One struct covers the union of both kinds' keys.
///
/// `Debug` is **hand-written** (not derived) so the `token` field never reaches a
/// log/diagnostic: a derived `Debug` would render it verbatim, and this struct is
/// exactly the kind of thing that ends up in a `{:?}` someday.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct GiteaConfig {
    /// The Gitea instance base URL (e.g. `https://gitea.example.com`).
    pub base_url: String,
    /// The single repository to poll, as `owner/name` (empty when polling an org).
    pub repo: String,
    /// The org to poll every repo of (empty when polling a single repo).
    pub org: String,
    /// The personal access token (empty when not given).
    pub token: String,
    /// The eligibility source label (issue trigger only; empty when not given).
    pub source_label: String,
    /// Restrict the PR-review trigger to the bot's own PRs (PR trigger only).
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
    /// Actions performed when a unit **parks awaiting human input** (the
    /// clarification gate; issue trigger only). The trigger manages the
    /// `afkd/awaiting-reply` label itself; these are optional extras.
    pub on_needs_input: Vec<LifecycleAction>,
    /// The comment-tail claim gate (issue trigger only): whose reply re-fires an
    /// issue afkd has already spoken on. `None` is the unset key — the claim path
    /// reads no comments at all; [`Anyone`](DiscussWith::Anyone) is an explicit
    /// value, not the same as omitting it.
    pub discuss_with: Option<DiscussWith>,
}

/// Redact `token` so a `{:?}` of a [`GiteaConfig`] can never spill it into a log
/// line; presence is shown as `<set>`/`<unset>` so the config stays debuggable.
impl std::fmt::Debug for GiteaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |s: &str| if s.is_empty() { "<unset>" } else { "<set>" };
        f.debug_struct("GiteaConfig")
            .field("base_url", &self.base_url)
            .field("repo", &self.repo)
            .field("org", &self.org)
            .field("token", &redact(&self.token))
            .field("source_label", &self.source_label)
            .field("author_me", &self.author_me)
            .field("max_attempts", &self.max_attempts)
            .field("poll_interval", &self.poll_interval)
            .field("on_claim", &self.on_claim)
            .field("on_done", &self.on_done)
            .field("on_fail", &self.on_fail)
            .field("on_needs_input", &self.on_needs_input)
            .field("discuss_with", &self.discuss_with)
            .finish()
    }
}

/// The issue trigger's full key set: the shared keys plus `source_label`,
/// `discuss_with` and `on_needs_input`.
const ALLOWED_ISSUE_KEYS: &[&str] = &[
    "base_url",
    "repo",
    "org",
    "token",
    "source_label",
    "discuss_with",
    "max_attempts",
    "poll_interval",
    "on_claim",
    "on_done",
    "on_fail",
    "on_needs_input",
];

/// The PR-review trigger's full key set: the shared keys plus `author_me` (and,
/// notably, **not** `source_label`).
const ALLOWED_PR_KEYS: &[&str] = &[
    "base_url",
    "repo",
    "org",
    "token",
    "author_me",
    "max_attempts",
    "poll_interval",
    "on_claim",
    "on_done",
    "on_fail",
];

/// The subset of [`ALLOWED_ISSUE_KEYS`] a `trigger gitea_issue { … }` block may write
/// **more than once**: the one login list it reads as a sequence. Every other key is
/// single-valued — one repo, one token, one `on_done` — so a repeat is a fault.
const REPEATABLE_ISSUE_KEYS: &[&str] = &["discuss_with"];

/// The subset of [`ALLOWED_PR_KEYS`] a `trigger gitea_pr_review { … }` block may write
/// **more than once**: **none**. The PR trigger reads no key as a sequence.
const REPEATABLE_PR_KEYS: &[&str] = &[];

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
/// PR-review key sets and the `on_*` block's [`LIFECYCLE_KEYS`]. The one queryable
/// surface tooling needs to prove the grammar highlights every Gitea key (the VS
/// Code grammar drift guard); a view of the private tables, not a second copy.
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = ALLOWED_ISSUE_KEYS
        .iter()
        .chain(ALLOWED_PR_KEYS)
        .chain(LIFECYCLE_KEYS)
        .copied()
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Validate `settings` into a [`GiteaConfig`] for the **issue** trigger, or report
/// the first bad setting. Allows `source_label`; rejects `author_me`.
pub fn issue_config(settings: &SettingsTree) -> Result<GiteaConfig, SettingsError> {
    settings.reject_unknown(ALLOWED_ISSUE_KEYS, REPEATABLE_ISSUE_KEYS)?;
    let mut cfg = shared_config(settings)?;
    cfg.source_label = settings
        .opt_scalar("source_label")
        .unwrap_or_default()
        .to_string();
    // `on_needs_input` fires after a run that needs input, so its facts are available.
    cfg.on_needs_input = parse_actions(settings.block("on_needs_input"), true)?;
    cfg.discuss_with = parse_discuss_with(settings)?;
    Ok(cfg)
}

/// Parse the optional `discuss_with` tail gate off the issue trigger's block. An
/// absent key is `None` — today's claim path, which reads no comments at all. The
/// sole reserved operand `anyone` yields [`DiscussWith::Anyone`]; any other operand
/// list yields [`DiscussWith::Logins`], each operand a plain Gitea login. A present
/// but valueless key (`discuss_with`, or `discuss_with { … }`) names no author and
/// faults on its own key/line, rather than reading as absent — a gate the operator
/// asked for must never silently degrade into no gate.
fn parse_discuss_with(settings: &SettingsTree) -> Result<Option<DiscussWith>, SettingsError> {
    if !settings.has("discuss_with") {
        return Ok(None);
    }
    // `list` normalizes a single operand (Scalar) and many (List) alike; a
    // valueless key yields an empty list, which is the fault below.
    let ops = settings.list("discuss_with");
    if ops.is_empty() {
        return Err(SettingsError {
            key: "discuss_with".to_string(),
            line: settings.line_of("discuss_with"),
            problem: "`discuss_with` expects `anyone` or a login list".to_string(),
        });
    }
    if ops == ["anyone"] {
        Ok(Some(DiscussWith::Anyone))
    } else {
        Ok(Some(DiscussWith::Logins(ops)))
    }
}

/// Validate `settings` into a [`GiteaConfig`] for the **PR-review** trigger, or
/// report the first bad setting. Allows the `author_me` flag; rejects
/// `source_label`.
pub fn pr_review_config(settings: &SettingsTree) -> Result<GiteaConfig, SettingsError> {
    settings.reject_unknown(ALLOWED_PR_KEYS, REPEATABLE_PR_KEYS)?;
    let mut cfg = shared_config(settings)?;
    cfg.author_me = settings.has("author_me");
    Ok(cfg)
}

/// The shared validation body: the keys both kinds carry, plus the "exactly one of
/// `repo`/`org`" rule.
fn shared_config(settings: &SettingsTree) -> Result<GiteaConfig, SettingsError> {
    let repo = settings.opt_scalar("repo").unwrap_or_default().to_string();
    let org = settings.opt_scalar("org").unwrap_or_default().to_string();
    require_exactly_one_target(settings, &repo, &org)?;
    let cfg = GiteaConfig {
        base_url: settings
            .opt_scalar("base_url")
            .unwrap_or_default()
            .to_string(),
        repo,
        org,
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
        // Issue-only; `issue_config` fills them. The PR allow-list rejects both keys.
        on_needs_input: Vec::new(),
        discuss_with: None,
    };
    // The forge `token` is required in the config (it flows config → child env with no
    // process-env fallback — an omitted token authenticates as `""`). Checked LAST, so
    // any earlier fault (unknown key, target rule, bad `max_*`/duration) preempts it.
    settings.require_present("token")?;
    Ok(cfg)
}

/// Enforce that **exactly one** of `repo`/`org` is set: the trigger polls either a
/// single repo or every repo of an org, never both and never neither.
fn require_exactly_one_target(
    settings: &SettingsTree,
    repo: &str,
    org: &str,
) -> Result<(), SettingsError> {
    match (repo.is_empty(), org.is_empty()) {
        (false, true) | (true, false) => Ok(()),
        (true, true) => Err(SettingsError {
            key: "repo".to_string(),
            line: settings_line(settings),
            problem: "a gitea trigger needs exactly one of `repo` or `org` (neither was set)"
                .to_string(),
        }),
        (false, false) => Err(SettingsError {
            key: "org".to_string(),
            line: settings.line_of("org"),
            problem: "a gitea trigger takes exactly one of `repo` or `org` (both were set)"
                .to_string(),
        }),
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
/// `on_done`/`on_fail`/`on_needs_input`, `false` for the pre-run `on_claim`); it
/// gates a `@{run:…}` reference in a `comment` (ADR-0064).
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

/// Word a [`RunRefFault`] into a `comment` fault's `problem` (ADR-0064), shared by
/// both trigger kinds. The `path` half of `path:line` is stamped by the existing
/// `SettingsError → ConfigError` conversion, exactly as `comment`'s other faults are.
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
        assert!(DURATION_KEYS.iter().all(|k| ALLOWED_PR_KEYS.contains(k)));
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
            scalar("base_url", "https://gitea.example.com"),
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            scalar("source_label", "afkd/ready"),
            scalar("max_attempts", "2"),
            scalar("poll_interval", "1m"),
        ]))
        .expect("valid");
        assert_eq!(cfg.repo, "acme/widgets");
        assert_eq!(cfg.source_label, "afkd/ready");
        assert_eq!(cfg.max_attempts, 2);
        assert_eq!(
            cfg.poll_interval,
            DurationSpec::Fixed(Duration::from_secs(60))
        );
    }

    #[test]
    fn pr_review_config_reads_author_me_flag() {
        let cfg = pr_review_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            flag("author_me"),
        ]))
        .expect("valid");
        assert!(cfg.author_me);
    }

    #[test]
    fn pr_review_rejects_source_label() {
        // `source_label` is an issue-only key; under the PR allow-list it is an
        // unknown setting (not silently ignored).
        let err = pr_review_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("source_label", "afkd/ready"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "source_label");
    }

    /// A multi-operand entry (`discuss_with alice bob`): the grammar yields a
    /// [`SettingsValue::List`] for two or more operands.
    fn list(key: &str, items: &[&str]) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: Some(SettingsValue::List(
                items.iter().map(|s| s.to_string()).collect(),
            )),
            block: None,
        }
    }

    #[test]
    fn discuss_with_parses_anyone_and_logins() {
        // `anyone` (a lone reserved operand) ⇒ Anyone; any other operand list ⇒ the
        // logins themselves — no member refs to resolve, a Gitea author *is* a login.
        let parsed = |entry: SettingsEntry| {
            issue_config(&tree(vec![
                scalar("repo", "acme/widgets"),
                scalar("token", "PAT"),
                entry,
            ]))
            .expect("valid")
            .discuss_with
        };
        assert_eq!(
            parsed(scalar("discuss_with", "anyone")),
            Some(DiscussWith::Anyone)
        );
        assert_eq!(
            parsed(list("discuss_with", &["alice", "robertreviewer"])),
            Some(DiscussWith::Logins(vec![
                "alice".into(),
                "robertreviewer".into(),
            ]))
        );
        // A lone non-`anyone` operand is still a one-login allow-list.
        assert_eq!(
            parsed(scalar("discuss_with", "alice")),
            Some(DiscussWith::Logins(vec!["alice".into()]))
        );
        // The key joins `ALLOWED_ISSUE_KEYS`, so the provider's queryable vocabulary
        // (what the VS Code grammar drift guard reads) carries it too.
        assert!(settings_keys().contains(&"discuss_with"));
    }

    #[test]
    fn discuss_with_absent_is_none() {
        // Omitting the key leaves the gate unset — today's claim path, byte-for-byte.
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
        ]))
        .expect("valid");
        assert_eq!(cfg.discuss_with, None);
    }

    #[test]
    fn discuss_with_valueless_faults() {
        // A valueless `discuss_with` (a bare flag, or block-only) names no author. It
        // must fault on its own key/line rather than read as an absent gate — a gate
        // the operator asked for never silently degrades into no gate.
        for entry in [flag("discuss_with"), block("discuss_with", vec![])] {
            let err = issue_config(&tree(vec![
                scalar("repo", "acme/widgets"),
                scalar("token", "PAT"),
                entry,
            ]))
            .unwrap_err();
            assert_eq!(err.key, "discuss_with");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("anyone"), "{}", err.problem);
        }
    }

    #[test]
    fn pr_review_rejects_discuss_with() {
        // The tail gate is issue-only: the PR-review loop runs off the forge's
        // feedback watermark, a different signal, so under its allow-list the key is
        // unknown.
        let err = pr_review_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("discuss_with", "anyone"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "discuss_with");
    }

    #[test]
    fn issue_rejects_author_me() {
        // Symmetric to `pr_review_rejects_source_label`: `author_me` restricts the
        // PR-review poll to the bot's own PRs, so under the issue allow-list it is an
        // unknown setting (not silently ignored).
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            flag("author_me"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "author_me");
    }

    #[test]
    fn exactly_one_of_repo_or_org_is_required() {
        // Neither set.
        let err = issue_config(&tree(vec![scalar("token", "t")])).unwrap_err();
        assert!(err.problem.contains("neither"), "{}", err.problem);
        // Both set.
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("org", "acme"),
        ]))
        .unwrap_err();
        assert!(err.problem.contains("both"), "{}", err.problem);
        // Org alone (with the now-required token) is fine.
        assert!(issue_config(&tree(vec![scalar("org", "acme"), scalar("token", "PAT")])).is_ok());
    }

    #[test]
    fn unknown_key_is_rejected_with_a_hint() {
        let err = issue_config(&tree(vec![scalar("reepo", "x")])).unwrap_err();
        assert_eq!(err.key, "reepo");
        assert!(
            err.problem.contains("did you mean `repo`"),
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
        assert_unknown(pr_review_config(&tree(vec![block(&retired, vec![])])).unwrap_err());
    }

    #[test]
    fn lifecycle_block_parses_in_order_with_label_names() {
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            block(
                "on_claim",
                vec![flag("assign_me"), scalar("label_add", "afkd/claimed")],
            ),
            block(
                "on_fail",
                vec![scalar("label_remove", "afkd/claimed"), flag("unassign")],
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
                LifecycleAction::LabelAdd("afkd/claimed".into()),
            ]
        );
        assert_eq!(
            cfg.on_fail,
            vec![
                LifecycleAction::LabelRemove("afkd/claimed".into()),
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
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            block("on_done", vec![flag("comment")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert!(err.problem.contains("expects a comment"), "{}", err.problem);
    }

    #[test]
    fn a_run_reference_in_a_terminal_comment_parses() {
        // `on_done`/`on_fail`/`on_needs_input` receive the run's facts, so a `@{run:…}`
        // comment there is legal and carried verbatim (substituted at run end).
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            block(
                "on_done",
                vec![scalar("comment", "done in @{run:duration} — @{run:cost}")],
            ),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::Comment(
                "done in @{run:duration} — @{run:cost}".into()
            )]
        );
    }

    #[test]
    fn the_run_name_reference_is_terminal_only() {
        // `name` is a POST-run key, so the realistic run-log idiom parses verbatim
        // in a terminal moment and is a hard claim-time fault NAMING the key — the
        // two-set split (ADR-0067) is what keeps those two answers apart.
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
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
            scalar("repo", "acme/widgets"),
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
        // No run has happened at claim time, so a `@{run:…}` reference in an `on_claim`
        // comment is a hard fault stamped at the comment's line (ADR-0064).
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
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
        // An unrecognized run fact is a loud parse fault naming the key and the valid
        // set — never a silent empty string at run end.
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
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
    fn on_needs_input_parses_for_issues_and_is_rejected_for_prs() {
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            block(
                "on_needs_input",
                vec![scalar("label_add", "afkd/awaiting-reply"), flag("unassign")],
            ),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.on_needs_input,
            vec![
                LifecycleAction::LabelAdd("afkd/awaiting-reply".into()),
                LifecycleAction::Unassign,
            ]
        );
        // `on_needs_input` is issue-only: the PR allow-list rejects it.
        let err = pr_review_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            block("on_needs_input", vec![flag("unassign")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "on_needs_input");
    }

    /// Every lifecycle key is a **sequence** element, so an `on_done` body may
    /// repeat one: two `label_add` lines add two labels and two `comment` lines post
    /// two comments, in source order. `label_name` rejects the folded one-line form
    /// (`label_add "a" "b"`), so repeating the line is the only spelling there is.
    #[test]
    fn on_done_performs_two_label_adds_in_source_order() {
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT"),
            block(
                "on_done",
                vec![
                    scalar("label_add", "shipped"),
                    scalar("label_add", "reviewed ✅"),
                    scalar("comment", "landed in @{run:duration}"),
                    scalar("comment", "see the run log"),
                    flag("close"),
                ],
            ),
        ]))
        .expect("a repeated lifecycle action is legal");
        assert_eq!(
            cfg.on_done,
            vec![
                LifecycleAction::LabelAdd("shipped".into()),
                LifecycleAction::LabelAdd("reviewed ✅".into()),
                LifecycleAction::Comment("landed in @{run:duration}".into()),
                LifecycleAction::Comment("see the run log".into()),
                LifecycleAction::Close,
            ]
        );
    }

    /// The trigger block's own cardinality: `repo` is single-valued, so a second
    /// `repo` line is a load error naming the key and both lines — not a trigger
    /// that silently polls the first repo.
    #[test]
    fn a_repeated_repo_is_rejected() {
        let mut first = scalar("repo", "acme/widgets");
        first.line = 4;
        let mut second = scalar("repo", "acme/gadgets");
        second.line = 7;
        let err = issue_config(&tree(vec![
            first,
            scalar("token", "PAT"),
            scalar("source_label", "afkd/ready"),
            second,
        ]))
        .expect_err("a repeated repo is a load error");
        assert_eq!(err.key, "repo");
        assert_eq!(err.line, 7, "the repeat's line — the one to delete");
        assert_eq!(
            err.problem,
            "setting `repo` is set more than once (line 4 already set it); keep one"
        );
    }

    #[test]
    fn label_add_without_a_name_faults() {
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            block("on_claim", vec![flag("label_add")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "label_add");
        assert!(err.problem.contains("label name"), "{}", err.problem);
    }

    #[test]
    fn unknown_lifecycle_action_is_rejected() {
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            block("on_claim", vec![flag("teleport")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "teleport");
    }

    #[test]
    fn debug_redacts_the_token() {
        // The token must never render verbatim in `{:?}` — only as presence.
        let cfg = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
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
        let empty = GiteaConfig::default();
        assert!(format!("{empty:?}").contains("<unset>"));
    }

    #[test]
    fn token_is_required_present_ok_absent_faults() {
        // AC F: the forge `token` is required (with the target). Present ⇒ Ok; absent ⇒
        // a `SettingsError` on `token`, reported at the block line (never `0`).
        assert!(issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("token", "PAT")
        ]))
        .is_ok());
        let err = issue_config(&SettingsTree::from_entries_at(
            vec![scalar("repo", "acme/widgets")],
            4,
        ))
        .unwrap_err();
        assert_eq!(err.key, "token");
        assert_eq!(err.line, 4, "the block line, never 0");
    }

    #[test]
    fn a_bad_max_attempts_preempts_the_absent_token() {
        // D5 ordering: the cred check runs LAST, so an earlier fault (a bad
        // `max_attempts`) surfaces even though `token` is also absent.
        let err = issue_config(&tree(vec![
            scalar("repo", "acme/widgets"),
            scalar("max_attempts", "lots"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "max_attempts");
    }
}
