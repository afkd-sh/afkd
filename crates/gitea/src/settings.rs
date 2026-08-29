//! Validate a [`Trigger`]'s generic settings into a typed [`GiteaConfig`], and wire
//! its lifecycle moments to the shared action vocabulary (ADR-0031).
//!
//! Pure: no I/O, no network. Each trigger factory calls [`issue_config`] /
//! [`pr_review_config`] once at construction, so a bad setting becomes a
//! configuration error (with a source line) before any poll. The two kinds share
//! one config struct where their keys overlap (`base_url`/`repo`/`org`/`token`/…)
//! and reject against different allow-lists. The [`LifecycleAction`] vocabulary and
//! its parser are the forge triplet's shared ones ([`afkd_forge::lifecycle`]); what
//! this file owns of them is the wiring — which moments exist (this provider has a
//! fourth, `on_needs_input`), and which of them receive the run's facts. The core
//! names no vendor either way (ADR-0006).
//!
//! [`Trigger`]: afkd_config::Trigger

use std::time::Duration;

use afkd_config::{DurationSpec, SettingsError, SettingsTree};
use afkd_forge::lifecycle::{parse_actions, settings_line, LIFECYCLE_KEYS};

/// The lifecycle action vocabulary an `on_*` block is written in — one copy for the
/// three forge vendors, in [`afkd_forge::lifecycle`]. Re-exported so this provider's
/// callers keep naming it `afkd_gitea::LifecycleAction`; Gitea's own answer to it is
/// the replace-set/name-resolving dispatch in [`crate::common`].
pub use afkd_forge::lifecycle::LifecycleAction;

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
    /// How often a claimed issue is re-read **while its run is in flight** (issue
    /// trigger only), so a comment posted after the brief was written reaches the
    /// agent already working rather than only the issue's next fire. `None` — the
    /// unset key — runs no mid-run watch at all.
    ///
    /// A [`DurationSpec`], like `poll_interval`: a range (`30s..90s`) draws a fresh
    /// wait before every tick, so the watches of several concurrently-running issues
    /// de-correlate instead of hitting the forge in lockstep.
    pub follow_comments: Option<DurationSpec>,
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
            .field("follow_comments", &self.follow_comments)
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
    "follow_comments",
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
    "follow_comments",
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
pub const DURATION_KEYS: &[&str] = &["poll_interval", "follow_comments"];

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
    // The mid-run watch cadence. Unset ⇒ no watch, so an issue trigger costs exactly
    // what it did before the seam existed.
    cfg.follow_comments = parse_follow_comments(settings)?;
    Ok(cfg)
}

/// Parse the optional `follow_comments` mid-run watch cadence. Unset ⇒ `None` ⇒ no
/// watch at all, which is the default on both trigger kinds.
fn parse_follow_comments(settings: &SettingsTree) -> Result<Option<DurationSpec>, SettingsError> {
    settings
        .has("follow_comments")
        .then(|| settings.opt_duration_spec("follow_comments", DurationSpec::default()))
        .transpose()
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
    cfg.follow_comments = parse_follow_comments(settings)?;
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
        follow_comments: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    // The settings-tree constructors the fixtures below are built from; production no
    // longer names them, since the entry-level parse moved to `afkd_forge::lifecycle`.
    use afkd_config::{SettingsEntry, SettingsValue};

    /// Every declared duration key is one a gitea trigger actually recognizes, so
    /// renaming one cannot leave a stale declaration behind for the reload to
    /// canonicalize (ADR-0028 amendment).
    ///
    /// **At least one** of the two key sets, not both. The crate exports a single
    /// `DURATION_KEYS` that the wiring registers under both trigger kinds, and
    /// `follow_comments` is issue-only — but a key the PR trigger does not allow is
    /// one `reject_unknown` refuses before any value exists to canonicalize, so
    /// listing it under that kind is inert. What the anti-stale rule actually needs is
    /// that no declared key is recognized by *neither*, which is what this asserts;
    /// the per-set membership below then pins which trigger each one belongs to.
    #[test]
    fn every_duration_key_is_recognized_by_a_trigger() {
        assert_eq!(DURATION_KEYS, ["poll_interval", "follow_comments"]);
        assert!(DURATION_KEYS
            .iter()
            .all(|k| ALLOWED_ISSUE_KEYS.contains(k) || ALLOWED_PR_KEYS.contains(k)));
        // `poll_interval` is shared; `follow_comments` is the issue trigger's alone.
        assert!(ALLOWED_ISSUE_KEYS.contains(&"poll_interval"));
        assert!(ALLOWED_PR_KEYS.contains(&"poll_interval"));
        // `follow_comments` is shared too: both kinds run a mid-run comment watch.
        assert!(ALLOWED_ISSUE_KEYS.contains(&"follow_comments"));
        assert!(ALLOWED_PR_KEYS.contains(&"follow_comments"));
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

    /// The half of the lifecycle parse this crate still owns: the **wiring**. The
    /// vocabulary and every fault it can raise belong to `afkd_forge::lifecycle` and are
    /// tested there once; what is only provable here is that each moment reaches that
    /// parser under its own `run_refs_allowed` — `on_claim` runs before any fire, the
    /// three post-run moments (this provider's `on_needs_input` included) after one —
    /// and that each block lands in its own field, in order.
    #[test]
    fn lifecycle_blocks_wire_each_moment_to_its_run_ref_rule() {
        let terminal = "done in @{run:duration} — log @{run:name}";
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
            block("on_done", vec![flag("close"), scalar("comment", terminal)]),
            block("on_needs_input", vec![scalar("comment", terminal)]),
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
                LifecycleAction::Comment(terminal.into()),
            ]
        );
        // The clarification gate fires after a run, so it receives the facts too.
        assert_eq!(
            cfg.on_needs_input,
            vec![LifecycleAction::Comment(terminal.into())]
        );

        // The very same comment is a hard fault at claim time — and on both entry
        // points, since they read `on_claim` through one shared body (ADR-0064).
        for entry_point in [
            issue_config as fn(&SettingsTree) -> Result<GiteaConfig, SettingsError>,
            pr_review_config,
        ] {
            let err = entry_point(&tree(vec![
                scalar("repo", "acme/widgets"),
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
