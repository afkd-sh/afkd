//! The GitLab **mid-run watch**: how you ask GitLab for an item's notes. Everything
//! decided about them belongs to the spine's shared
//! [`CommentWatcher`](afkd_forge::watch::CommentWatcher).
//!
//! One module serves both triggers: GitLab routes issues and merge requests through
//! the same notes endpoint, distinguished by [`ItemKind`]. A `Note` is GitLab's own
//! type, so unlike gitea/github it maps onto the watch's shape here rather than
//! through the shared `From` impl.

use std::sync::Arc;

use afkd_forge::watch::{CommentWatcher, WatchSpec, WatchedComment};

use crate::client::{GitlabClient, ItemKind, Project};

/// The watcher for one claimed issue or merge request: the spine's [`CommentWatcher`]
/// over a fetch that re-reads this item's notes.
///
/// `noun` is how a delivered message names the item ("this issue" / "this merge
/// request"); `seen` is seeded with the note ids the claim already read, and `memory`
/// is what the claim remembers — the record of what has already been delivered,
/// restored into a retry or follow-up round's freshly written brief, and the cursor
/// every attempt of the claim shares.
pub(crate) fn watcher(
    client: Arc<dyn GitlabClient>,
    project: Project,
    kind: ItemKind,
    iid: u64,
    seen: Vec<u64>,
    spec: WatchSpec<'_>,
) -> CommentWatcher {
    let fetch = Box::new(move || {
        let notes = client.list_notes(&project, kind, iid).ok()?;
        Some(
            notes
                .into_iter()
                .map(|n| WatchedComment {
                    id: n.id.to_string(),
                    author: n.author.username.clone(),
                    author_name: n.author.username,
                    body: n.body,
                    at: n.created_at,
                })
                .collect(),
        )
    });
    CommentWatcher::new(fetch, seen, spec)
}
