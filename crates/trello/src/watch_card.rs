//! The Trello **mid-run watch**: how you ask a board for a card's comments. Everything
//! decided about them belongs to the spine's shared
//! [`CommentWatcher`](afkd_forge::watch::CommentWatcher).
//!
//! Trello is the vendor the watch's neutral shape was widened for. Its comment id is a
//! string, not a number, and its author is a **member id** distinct from the display
//! name — so the identity the self-check compares and the handle the brief attributes
//! to are two different values here, where on the three forges they are one login.

use std::sync::Arc;

use afkd_forge::watch::{CommentWatcher, WatchSpec, WatchedComment};

use crate::board::BoardClient;

/// The watcher for one claimed card: the spine's [`CommentWatcher`] over a fetch that
/// re-reads this card's comments.
///
/// `memory` is what the claim remembers — the record of what has already been
/// delivered, restored into a retry or follow-up round's freshly written brief, and
/// the cursor every attempt of the claim shares.
pub(crate) fn watcher(
    board: Arc<dyn BoardClient>,
    card_id: String,
    seen: Vec<String>,
    spec: WatchSpec<'_>,
) -> CommentWatcher {
    let fetch = Box::new(move || {
        let comments = board.card_comments(&card_id).ok()?;
        Some(
            comments
                .into_iter()
                .map(|c| WatchedComment {
                    id: c.id,
                    // The member id is the identity key the self-check compares…
                    author: c.author,
                    // …while the resolved display name is what the brief attributes to.
                    author_name: c.author_name,
                    body: c.text,
                    at: c.posted_at,
                })
                .collect(),
        )
    });
    CommentWatcher::new(fetch, seen, spec)
}
