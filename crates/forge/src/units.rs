//! The **PR/issue data vocabulary**: the plain value types a forge trigger's units
//! are made of — the repository coordinate, the user, the issue, the pull request,
//! and the comment/review pair the feedback watermark reads.
//!
//! These are the shape of the work, not the shape of a vendor's API. The endpoint
//! path, the query key, the payload and the auth header stay in each vendor's
//! `client.rs`, which decodes its own JSON *into* these types; two forges whose APIs
//! are the same shape then carry one definition between them instead of two that
//! drift apart a field at a time.
//!
//! Nothing here reaches the network or the clock: they are data plus two trivial
//! readers ([`Repo::parse`], [`Issue::has_label`]). The pure decisions built on top
//! of them — the watermark and the feedback delta — are [`crate::feedback`].

use std::time::SystemTime;

/// A repository coordinate: the `(owner, name)` pair parsed once from the
/// `repo "owner/name"` setting (or each entry of an org's repo list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// The repository owner (a user or org login).
    pub owner: String,
    /// The repository name.
    pub name: String,
}

impl Repo {
    /// Parse an `"owner/name"` string into a [`Repo`], or `None` if it is not
    /// exactly two non-empty slash-separated segments.
    pub fn parse(full: &str) -> Option<Repo> {
        let (owner, name) = full.split_once('/')?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return None;
        }
        Some(Repo {
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }

    /// The `"owner/name"` rendering.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A forge user, identified by login. The token's own login is the claim identity
/// and the `author_me` filter; each vendor resolves it through its own client seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The user's login handle.
    pub login: String,
}

/// An issue: the unit of work the issue trigger turns into a run. A forge models a
/// PR as an issue too, so the claim fields (`assignees`/`labels`) apply to both.
/// Labels are carried by **name**; resolving a name to whatever id a removal needs
/// is the vendor's business, not the unit's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The per-repo issue number, the natural work-unit id.
    pub number: u64,
    /// The issue title (the first line of the task brief).
    pub title: String,
    /// The issue body (the task brief; empty when absent).
    pub body: String,
    /// The issue state (`open`/`closed`).
    pub state: String,
    /// The names of the labels currently on the issue.
    pub labels: Vec<String>,
    /// The users currently assigned to the issue.
    pub assignees: Vec<User>,
}

impl Issue {
    /// Whether the issue carries a label named `name`.
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|l| l == name)
    }

    /// Whether `login` is one of the issue's assignees. The assignment-gated
    /// eligibility fallback used when a repo does not define the source label.
    pub fn assigned_to(&self, login: &str) -> bool {
        self.assignees.iter().any(|u| u.login == login)
    }
}

/// A pull request: the unit of work the PR-review trigger iterates. `head_branch`
/// is threaded into the run so a prompted `git fetch`/checkout reconstructs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// The per-repo PR number.
    pub number: u64,
    /// The PR title.
    pub title: String,
    /// The PR body.
    pub body: String,
    /// The PR's head branch (the pushed branch the iteration run checks out).
    pub head_branch: String,
    /// The PR author (matched against the bot's own login for `author_me`).
    pub user: User,
}

/// A top-level issue/PR discussion comment, with its author and its two times.
///
/// The two are **not** interchangeable, and each has one reader: `created_at` is
/// when the comment was written, the order a claim marker reads (an edit cannot
/// reshuffle who spoke first); `updated_at` is when it was last touched, the one
/// the feedback watermark compares (an edit *is* something new to answer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueComment {
    /// The comment's stable id.
    pub id: u64,
    /// The comment body.
    pub body: String,
    /// The comment author.
    pub user: User,
    /// When the comment was created, as the forge reports it (RFC-3339).
    pub created_at: SystemTime,
    /// When the comment was last updated, as the forge reports it (RFC-3339).
    pub updated_at: SystemTime,
}

/// A pull-request review, with its author and submission time (the `submitted_at`
/// the watermark compares alongside comment `updated_at`s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// The review's stable id.
    pub id: u64,
    /// The review author.
    pub user: User,
    /// When the review was submitted, as the forge reports it (RFC-3339).
    pub submitted_at: SystemTime,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one definition of the `owner/name` grammar both vendors' settings feed:
    /// exactly two non-empty segments, and `full_name` round-trips what `parse` took.
    #[test]
    fn repo_parse_rejects_malformed() {
        assert_eq!(
            Repo::parse("a/b"),
            Some(Repo {
                owner: "a".into(),
                name: "b".into()
            })
        );
        assert!(Repo::parse("no-slash").is_none());
        assert!(Repo::parse("a/b/c").is_none());
        assert!(Repo::parse("/b").is_none());
        // The empty-name half of the same rule, which neither vendor copy covered.
        assert!(Repo::parse("a/").is_none());
        assert!(Repo::parse("/").is_none());
        assert!(Repo::parse("").is_none());
        // What the run's repo env carries is what was configured.
        assert_eq!(
            Repo::parse("acme/widgets").map(|r| r.full_name()),
            Some("acme/widgets".to_string())
        );
    }

    /// The two issue readers the eligibility rules gate on, over a label/assignee set
    /// that is not the trivial one: a namespaced label, a label that is a prefix of
    /// another, a non-ASCII login, and a case difference — all of which must match
    /// exactly rather than loosely.
    #[test]
    fn label_and_assignee_lookups_match_exactly() {
        let issue = Issue {
            number: 42,
            title: "Küchenspüle leaks".into(),
            body: String::new(),
            state: "open".into(),
            labels: vec!["afkd/ready".into(), "afkd/ready-soon".into(), "P1".into()],
            assignees: vec![
                User {
                    login: "bob-döner".into(),
                },
                User {
                    login: "alice".into(),
                },
            ],
        };
        assert!(issue.has_label("afkd/ready"));
        assert!(issue.has_label("afkd/ready-soon"));
        assert!(!issue.has_label("afkd/read"), "no prefix match");
        assert!(!issue.has_label("p1"), "label match is case-sensitive");
        assert!(issue.assigned_to("bob-döner"));
        assert!(!issue.assigned_to("bob-doner"), "no unicode folding");
        assert!(!issue.assigned_to("Alice"), "login match is case-sensitive");

        // The zero case: an unlabelled, unassigned issue answers no to everything.
        let bare = Issue {
            labels: Vec::new(),
            assignees: Vec::new(),
            ..issue
        };
        assert!(!bare.has_label("afkd/ready"));
        assert!(!bare.assigned_to("alice"));
    }
}
