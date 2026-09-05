//! The GitHub **mid-run watch**: how you ask GitHub for a unit's comments. Everything
//! decided about them belongs to the spine's shared
//! [`CommentWatcher`](afkd_forge::watch::CommentWatcher).
//!
//! One module serves both triggers: GitHub models a PR as an issue, so a PR's review
//! thread is read through the same comments endpoint an issue's is.

use std::sync::Arc;

use afkd_forge::watch::{CommentWatcher, WatchSpec, WatchedComment};

use crate::client::{GithubClient, Repo};

/// The watcher for one claimed issue or PR: the spine's [`CommentWatcher`] over a
/// fetch that re-reads this unit's comments.
///
/// `noun` is how a delivered message names the unit ("this issue" / "this pull
/// request"); `seen` is seeded with the comment ids the claim already read, and
/// `memory` is what the claim remembers — the record of what has already been
/// delivered, restored into a retry or follow-up round's freshly written brief, and
/// the cursor every attempt of the claim shares.
pub(crate) fn watcher(
    client: Arc<dyn GithubClient>,
    repo: Repo,
    number: u64,
    seen: Vec<u64>,
    spec: WatchSpec<'_>,
) -> CommentWatcher {
    let fetch = Box::new(move || {
        let comments = client.list_issue_comments(&repo, number).ok()?;
        Some(comments.into_iter().map(WatchedComment::from).collect())
    });
    CommentWatcher::new(fetch, seen, spec)
}
