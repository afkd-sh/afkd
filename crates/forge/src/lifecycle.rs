//! The **lifecycle-action vocabulary** and its parser: the six actions a forge
//! trigger's `on_claim`/`on_done`/`on_fail` block is written in, and the parse that
//! flattens such a block into an ordered list of them (ADR-0031, ADR-0041).
//!
//! The vocabulary is vendor-blind — the same six keys, the same faults, the same
//! `@{run:…}` legality rule (ADR-0064) on all three forges — so it lives here once
//! rather than once per vendor, where a change to the run-fact vocabulary had to be
//! made three times and a vendor that was missed diverged silently. Each vendor's
//! `settings.rs` chains [`LIFECYCLE_KEYS`] into its own allow-list union and calls
//! [`parse_actions`] for each of its moments; which moment is wired with
//! `run_refs_allowed` is the vendor's own answer, since only it knows its moments
//! (gitea and trello have a fourth, `on_park`).
//!
//! What stays per-vendor is the **dispatch**, in each vendor's `common.rs`: Gitea
//! replaces the assignee set where GitHub adds and removes one and GitLab works by
//! user id, and a label removal is by name on GitHub/GitLab but name-resolved-to-id
//! on Gitea. An action is one word here and three different API calls there.
//!
//! Not to be confused with the tree's two other `LifecycleAction`s:
//! [`afkd_config::LifecycleAction`] is the per-service verb set of ADR-0052 §3
//! (`Start`/`Stop`/`Restart`/`Trigger` — the `afkd_*` workflow steps), and
//! `afkd_trello::settings::LifecycleAction` is Trello's card vocabulary
//! (`MarkComplete`/`Archive`/`MoveTo`/`AddLabel`/`AddMember`/…, which spells a label
//! removal `remove_label` where the forges spell it `label_remove`). This one is the
//! forge triplet's, and only theirs.

use afkd_config::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
use afkd_engine::run_ref::{self, RunRefFault};

/// A lifecycle action performed on a unit — an issue, a PR or an MR — at a moment in
/// its life. The settings parser flattens an `on_*` block into a flat, ordered list
/// of these; the vendor's `common.rs` performs each against its own API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAction {
    /// Assign the unit to the bot (the token's own user).
    AssignMe,
    /// Take the bot off the unit's assignees (release it for a human).
    Unassign,
    /// Add a named label.
    LabelAdd(String),
    /// Remove a named label — by name, never an all-clearing bare path.
    LabelRemove(String),
    /// Close the unit (state → closed).
    Close,
    /// Post a literal comment on the unit.
    Comment(String),
}

/// The lifecycle actions an `on_*` block recognizes.
pub const LIFECYCLE_KEYS: &[&str] = &[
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
/// [`label_name`]). A const alias of [`LIFECYCLE_KEYS`], so the fact stays true when
/// a new action joins the vocabulary.
pub const LIFECYCLE_REPEATABLE_KEYS: &[&str] = LIFECYCLE_KEYS;

/// Parse a lifecycle `on_*` block into a flat, ordered list of leaf actions.
///
/// Each entry is a lifecycle action: a bare `assign_me`/`unassign`/`close` flag,
/// or a `label_add`/`label_remove` whose own scalar value names the label. An
/// absent block is an empty list.
/// `run_refs_allowed` is whether this moment receives the run's facts (`true` for
/// the terminal moments — `on_done`/`on_fail`, and gitea's and trello's `on_park`
/// — `false` for the pre-run `on_claim`); it gates a `@{run:…}` reference in a
/// `comment` (ADR-0064).
pub fn parse_actions(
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
pub fn label_name(entry: &SettingsEntry, key: &str) -> Result<String, SettingsError> {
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
/// Substitution itself happens later, in the vendor's `do_action` against the run's
/// facts.
pub fn comment_text(
    entry: &SettingsEntry,
    run_refs_allowed: bool,
) -> Result<String, SettingsError> {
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

/// Word a [`RunRefFault`] into a `comment` fault's `problem` (ADR-0064), for every
/// trigger kind. The `path` half of `path:line` is stamped by the existing
/// `SettingsError → ConfigError` conversion, exactly as `comment`'s other faults are.
pub fn run_ref_problem(fault: RunRefFault) -> String {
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

/// The line of the first entry (for a block-level fault), or 0 when empty. Not
/// lifecycle-specific: it locates a fault the whole trigger block owns, which is why
/// each vendor's own target rule (`require_repo` / `require_project` /
/// `require_exactly_one_target`) reaches for it too.
pub fn settings_line(settings: &SettingsTree) -> usize {
    settings.entries().first().map_or(0, |e| e.line)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The same entry, moved to a source line of its own — so a fault's `line` is
    /// provably the offending entry's, not the block's first.
    fn at(mut entry: SettingsEntry, line: usize) -> SettingsEntry {
        entry.line = line;
        entry
    }

    /// One `on_*` body, as the grammar hands it to [`parse_actions`].
    fn body(entries: Vec<SettingsEntry>) -> SettingsTree {
        SettingsTree::from_entries(entries)
    }

    fn parse(
        entries: Vec<SettingsEntry>,
        run_refs_allowed: bool,
    ) -> Result<Vec<LifecycleAction>, SettingsError> {
        parse_actions(Some(&body(entries)), run_refs_allowed)
    }

    #[test]
    fn lifecycle_block_parses_in_order_with_label_names() {
        // A claim body and a terminal body, in the spellings the manuals use: slashed
        // label names, a repeated key (two `label_add`s, two `comment`s — an `on_*` body
        // is a *sequence*, so both survive in source order), and a non-ASCII label.
        assert_eq!(
            parse(
                vec![flag("assign_me"), scalar("label_add", "afkd/claimed")],
                false
            )
            .expect("valid"),
            vec![
                LifecycleAction::AssignMe,
                LifecycleAction::LabelAdd("afkd/claimed".into()),
            ]
        );
        assert_eq!(
            parse(
                vec![scalar("label_remove", "afkd/claimed"), flag("unassign")],
                true
            )
            .expect("valid"),
            vec![
                LifecycleAction::LabelRemove("afkd/claimed".into()),
                LifecycleAction::Unassign,
            ]
        );
        assert_eq!(
            parse(
                vec![
                    scalar("label_add", "shipped"),
                    scalar("label_add", "reviewed ✅"),
                    scalar("comment", "landed in @{run:duration} — @{run:cost}"),
                    scalar("comment", ""),
                    flag("close"),
                ],
                true
            )
            .expect("a repeated lifecycle action is legal"),
            vec![
                LifecycleAction::LabelAdd("shipped".into()),
                LifecycleAction::LabelAdd("reviewed ✅".into()),
                LifecycleAction::Comment("landed in @{run:duration} — @{run:cost}".into()),
                // An empty comment parses; the API is the one that rejects an empty body.
                LifecycleAction::Comment(String::new()),
                LifecycleAction::Close,
            ]
        );
        // A `"""…"""` comment body: multi-line markdown with wide glyphs and a run
        // reference inside it. The text is carried through byte for byte — the parser
        // neither trims it nor folds its lines (substitution happens at run end).
        let markdown =
            "## 完了 ✅\n\n- duration: @{run:duration}\n- cost: @{run:cost}\n\nsee the run log.";
        assert_eq!(
            parse(vec![scalar("comment", markdown)], true).expect("valid"),
            vec![LifecycleAction::Comment(markdown.into())]
        );

        // The two zero-output shapes: an empty body and an absent block are both no actions.
        assert_eq!(parse(vec![], true).expect("valid"), vec![]);
        assert_eq!(parse_actions(None, false).expect("valid"), vec![]);
    }

    #[test]
    fn unknown_lifecycle_action_is_rejected() {
        let err = parse(vec![at(flag("teleport"), 11)], false).unwrap_err();
        assert_eq!(err.key, "teleport");
        assert_eq!(err.line, 11, "the offending entry's own line");
    }

    #[test]
    fn label_add_without_a_name_faults() {
        // The flag form names no label — and neither does the block form.
        let err = parse(vec![flag("label_add")], false).unwrap_err();
        assert_eq!(err.key, "label_add");
        assert!(err.problem.contains("label name"), "{}", err.problem);
        let err = parse(vec![at(flag("label_remove"), 9)], true).unwrap_err();
        assert_eq!(err.key, "label_remove");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("label name"), "{}", err.problem);
    }

    #[test]
    fn comment_without_text_faults() {
        let err = parse(vec![at(flag("comment"), 7)], true).unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 7);
        assert!(err.problem.contains("expects a comment"), "{}", err.problem);
    }

    #[test]
    fn a_run_reference_in_a_claim_comment_faults() {
        // No run has happened at claim time, so a `@{run:…}` reference under
        // `run_refs_allowed: false` is a hard fault stamped at the comment's line
        // (ADR-0064) — never a silently empty substitution later.
        let err = parse(
            vec![
                flag("assign_me"),
                at(scalar("comment", "cost @{run:cost}"), 14),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 14);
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
        let err = parse(vec![scalar("comment", "@{run:bogus}")], true).unwrap_err();
        assert_eq!(err.key, "comment");
        assert!(
            err.problem.contains("unknown run fact `bogus`")
                && err.problem.contains("duration, cost, turns, name"),
            "{}",
            err.problem
        );
        // At claim time the moment rule preempts the key check: the same text faults on
        // *when* it was written, not on what it named.
        let err = parse(vec![scalar("comment", "@{run:bogus}")], false).unwrap_err();
        assert!(
            err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn the_run_name_reference_is_terminal_only() {
        // `name` is a POST-run key, so the realistic run-log idiom parses verbatim in a
        // terminal moment and is a hard claim-time fault NAMING the key — the two-set
        // split (ADR-0067) is what keeps those two answers apart. Same fixture, both ways.
        let idiom = "log: .afkd/runs/@{service}/@{run:name}/run.log";
        assert_eq!(
            parse(vec![scalar("comment", idiom)], true).expect("valid"),
            vec![LifecycleAction::Comment(idiom.into())]
        );
        let err = parse(vec![scalar("comment", idiom)], false).unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 3);
        assert!(
            err.problem.contains("`@{run:name}`")
                && err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    /// [`settings_line`] locates a block-level fault (a missing target) at the block's
    /// first entry, and answers 0 for an empty block — there is no line to point at.
    #[test]
    fn settings_line_reads_the_first_entry_or_zero() {
        assert_eq!(
            settings_line(&body(vec![
                at(scalar("token", "PAT"), 6),
                flag("author_me")
            ])),
            6
        );
        assert_eq!(settings_line(&body(vec![])), 0);
    }
}
