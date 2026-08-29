//! The Gitea **mid-run watch**: how you ask Gitea for a unit's comments. Everything
//! decided about them belongs to the spine's shared
//! [`CommentWatcher`](afkd_forge::watch::CommentWatcher).
//!
//! One module serves both triggers: Gitea models a PR as an issue, so a PR's review
//! thread is read through the same comments endpoint.
//!
//! Read the eligibility half ([`tail_decision`](crate::trigger_issue)) beside this and
//! note they are deliberately separate: firing is a guarded decision with a claim
//! behind it, while this is not a decision at all — whatever a human said, the agent
//! hears, and the agent judges.

use std::sync::Arc;

use afkd_forge::watch::{CommentWatcher, WatchSpec, WatchedComment};

use crate::client::{GiteaClient, Repo};

/// The watcher for one claimed issue or PR: the spine's [`CommentWatcher`] over a
/// fetch that re-reads this unit's comments.
///
/// `noun` is how a delivered message names the unit ("this issue" / "this pull
/// request") — the two triggers share this fetch but not their vocabulary. `seen` is
/// seeded with the comment ids the claim already read, so the thread the brief was
/// built from is never re-delivered as though it were new.
pub(crate) fn watcher(
    client: Arc<dyn GiteaClient>,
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

#[cfg(test)]
mod tests {
    //! No network: every test drives the in-memory `MockClient`.

    use super::*;
    use afkd_forge::watch::{UnitWatcher, WatchSpec};
    use afkd_forge::TASK_FILE;
    use std::sync::Mutex;

    use crate::client::MockClient;
    use afkd_forge::claim::claim_text;

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    /// The issue every test watches.
    const ISSUE: u64 = 7;

    /// A watcher over a mock seeded with one standing human comment (id 1), already
    /// accounted for — the shape a claim leaves behind. Returns the mock so a test can
    /// add to the thread between polls, which is what "someone commented mid-run"
    /// physically is.
    fn watching() -> (CommentWatcher, Arc<MockClient>, tempfile::TempDir) {
        let scratch = tempfile::TempDir::new().unwrap();
        std::fs::write(
            scratch.path().join(TASK_FILE),
            "Fix the flag\n\nIt is spelled wrong.",
        )
        .unwrap();
        let mock = Arc::new(MockClient::new("afkd-bot"));
        mock.add_comment_body(ISSUE, 1, "robin", "the original ask", 100);
        let w = watcher(
            Arc::clone(&mock) as Arc<dyn GiteaClient>,
            repo(),
            ISSUE,
            vec![1],
            WatchSpec {
                me: "afkd-bot".into(),
                scratch: scratch.path(),
                history: Arc::default(),
                noun: "this issue",
            },
        );
        (w, mock, scratch)
    }

    /// What the attempt's brief says right now.
    fn brief(scratch: &tempfile::TempDir) -> String {
        std::fs::read_to_string(scratch.path().join(TASK_FILE)).unwrap()
    }

    /// The plain case: a comment lands mid-run and is delivered, attributed, once.
    #[test]
    fn a_new_comment_is_delivered_once_and_attributed() {
        let (mut w, mock, _scratch) = watching();
        assert!(w.poll().is_empty(), "nothing new yet");

        mock.add_comment_body(ISSUE, 2, "robin", "also: keep the old flag working", 200);
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1, "one message for the poll");
        assert!(delivered[0].contains("**robin:** also: keep the old flag working"));
        assert!(
            delivered[0].contains("while you were working"),
            "it says why it arrived: {}",
            delivered[0]
        );
        assert!(
            !delivered[0].contains("the original ask"),
            "the brief's own comment is not re-delivered"
        );
        assert!(w.poll().is_empty(), "and it is not delivered twice");
    }

    /// afkd's own comment is not fed back to afkd — the case that matters is the agent
    /// posting an ask mid-run and then reading its own question as an instruction.
    #[test]
    fn the_bots_own_comment_is_never_delivered_back() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "afkd-bot", "which backoff should I use?", 200);
        assert!(w.poll().is_empty(), "afkd does not answer itself");
    }

    /// A claim marker is the lock's bookkeeping — ours *or* a rival's, which carries a
    /// different login and would otherwise read as a human speaking.
    #[test]
    fn a_claim_marker_is_not_a_message() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "afkd-bot", &claim_text("afkd-bot"), 200);
        mock.add_comment_body(ISSUE, 3, "rival-bot", &claim_text("rival-bot"), 300);
        assert!(w.poll().is_empty(), "neither marker is conversation");
    }

    /// A bot comment between two human ones does not swallow the later human — the
    /// failure an `updated_at` watermark would have, and the reason the cursor is ids.
    #[test]
    fn a_bot_comment_does_not_swallow_the_human_reply_after_it() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "afkd-bot", "working on it", 200);
        mock.add_comment_body(ISSUE, 3, "robin", "actually, use exponential backoff", 300);
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].contains("actually, use exponential backoff"));
        assert!(!delivered[0].contains("working on it"));
    }

    /// Two comments inside one interval arrive as ONE message, oldest-first: they are
    /// one thing the human said, and answering the first without having read the
    /// second is worse than waiting a tick.
    #[test]
    fn several_comments_in_one_interval_are_one_message_oldest_first() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 3, "björn-öst", "and the second point", 300);
        mock.add_comment_body(ISSUE, 2, "robin", "one more thing", 200);
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1, "one message, not two");
        let first = delivered[0]
            .find("one more thing")
            .expect("the older is in");
        let second = delivered[0]
            .find("and the second point")
            .expect("so is the newer");
        assert!(first < second, "oldest-first: {}", delivered[0]);
        assert!(
            delivered[0].contains("**björn-öst:**"),
            "each is attributed"
        );
    }

    /// An unseeded watch (the default claim path reads no comments at all) establishes
    /// its baseline on the first poll instead of dumping the whole existing thread into
    /// the agent's lap as though it were new.
    #[test]
    fn an_unseeded_watch_baselines_rather_than_delivering_the_backlog() {
        let mock = Arc::new(MockClient::new("afkd-bot"));
        mock.add_comment_body(ISSUE, 1, "robin", "the standing discussion", 100);
        mock.add_comment_body(ISSUE, 2, "alice", "and a reply to it", 200);
        let scratch = tempfile::TempDir::new().unwrap();
        let mut w = watcher(
            Arc::clone(&mock) as Arc<dyn GiteaClient>,
            repo(),
            ISSUE,
            Vec::<u64>::new(),
            WatchSpec {
                me: "afkd-bot".into(),
                scratch: scratch.path(),
                history: Arc::default(),
                noun: "this issue",
            },
        );
        assert!(w.poll().is_empty(), "the backlog is the baseline, not news");
        mock.add_comment_body(ISSUE, 3, "robin", "NEW: also handle the empty case", 300);
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].contains("NEW: also handle the empty case"));
        assert!(!delivered[0].contains("the standing discussion"));
    }

    /// A forge that cannot be reached says nothing and does not advance its cursor: the
    /// comment it failed to read is delivered on the next tick, not lost.
    #[test]
    fn an_unreachable_forge_delivers_nothing_and_loses_nothing() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "robin", "the message that must survive", 200);
        mock.fail("list comments");
        assert!(w.poll().is_empty(), "a failed read is silent");
        mock.recover();
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1, "and the message survives the failure");
        assert!(delivered[0].contains("the message that must survive"));
    }

    /// An edit to an already-delivered comment is not a second delivery: the cursor is
    /// the id, so re-sending what the agent has already read cannot happen.
    #[test]
    fn editing_a_delivered_comment_does_not_redeliver_it() {
        let (mut w, mock, _scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "robin", "use backoff", 200);
        assert_eq!(w.poll().len(), 1);
        // The same comment id, touched later — an edit, not a new comment.
        mock.add_comment_edited(ISSUE, 2, "robin", "use EXPONENTIAL backoff", 200, 500);
        assert!(w.poll().is_empty(), "an edit is not a new comment");
    }

    /// **The reviewer-swallow case.** A run is several agents, and the inbox hands a
    /// message to exactly one of them — whichever happens to be running. If that is the
    /// reviewer, every agent after it must still be able to learn what was said, or the
    /// next implementer sees only "the reviewer wants X" with no idea where X came from.
    /// The written brief is what carries it across the handover.
    #[test]
    fn a_delivered_message_is_also_written_into_the_brief() {
        let (mut w, mock, scratch) = watching();
        assert!(
            !brief(&scratch).contains("keep the old flag"),
            "not there before"
        );

        mock.add_comment_body(ISSUE, 2, "robin", "also: keep the old flag working", 200);
        let delivered = w.poll();
        assert_eq!(delivered.len(), 1, "delivered live to whoever is running");

        // …and durably, for every agent that comes after.
        let brief = brief(&scratch);
        assert!(
            brief.contains("**robin:** also: keep the old flag working"),
            "the brief records what was delivered:\n{brief}"
        );
        assert!(
            brief.starts_with("Fix the flag\n\nIt is spelled wrong."),
            "and it is an append, not a rewrite:\n{brief}"
        );
    }

    /// Nothing said, nothing written: a quiet watch leaves the brief byte-identical to
    /// what the claim wrote.
    #[test]
    fn a_quiet_watch_leaves_the_brief_untouched() {
        let (mut w, _mock, scratch) = watching();
        let before = brief(&scratch);
        assert!(w.poll().is_empty());
        assert_eq!(brief(&scratch), before, "no delivery, no append");
    }

    /// Two deliveries append in order, and neither replaces the other — the brief is a
    /// running record of the conversation the run has had.
    #[test]
    fn successive_deliveries_accumulate_in_the_brief() {
        let (mut w, mock, scratch) = watching();
        mock.add_comment_body(ISSUE, 2, "robin", "first correction", 200);
        assert_eq!(w.poll().len(), 1);
        mock.add_comment_body(ISSUE, 3, "robin", "second correction", 300);
        assert_eq!(w.poll().len(), 1);

        let brief = brief(&scratch);
        let first = brief.find("first correction").expect("the first is kept");
        let second = brief
            .find("second correction")
            .expect("the second is added");
        assert!(first < second, "in the order they arrived:\n{brief}");
    }

    /// **The retry case.** Attempt 2 mints a fresh scratch and rewrites `task.md` from
    /// claim-time data, so everything attempt 1 was told mid-run is missing from it. The
    /// per-unit history restores it at watcher construction — otherwise a retry would
    /// silently start over from a brief that has un-learned the correction.
    #[test]
    fn a_second_attempt_recovers_what_the_first_was_told() {
        let history = Arc::new(Mutex::new(Vec::new()));
        let mock = Arc::new(MockClient::new("afkd-bot"));
        mock.add_comment_body(ISSUE, 1, "robin", "the original ask", 100);

        // Attempt 1: a correction lands and is delivered.
        let first_scratch = tempfile::TempDir::new().unwrap();
        std::fs::write(first_scratch.path().join(TASK_FILE), "Fix the flag").unwrap();
        let mut w1 = watcher(
            Arc::clone(&mock) as Arc<dyn GiteaClient>,
            repo(),
            ISSUE,
            vec![1],
            WatchSpec {
                me: "afkd-bot".into(),
                scratch: first_scratch.path(),
                history: Arc::clone(&history),
                noun: "this issue",
            },
        );
        mock.add_comment_body(ISSUE, 2, "robin", "it must stay backwards compatible", 200);
        assert_eq!(w1.poll().len(), 1);

        // Attempt 2: a brand-new scratch, rewritten from the claim-time brief.
        let second_scratch = tempfile::TempDir::new().unwrap();
        std::fs::write(second_scratch.path().join(TASK_FILE), "Fix the flag").unwrap();
        let _w2 = watcher(
            Arc::clone(&mock) as Arc<dyn GiteaClient>,
            repo(),
            ISSUE,
            vec![1],
            WatchSpec {
                me: "afkd-bot".into(),
                scratch: second_scratch.path(),
                history: Arc::clone(&history),
                noun: "this issue",
            },
        );
        let recovered = std::fs::read_to_string(second_scratch.path().join(TASK_FILE)).unwrap();
        assert!(
            recovered.contains("it must stay backwards compatible"),
            "the retry's brief carries what attempt 1 was told:\n{recovered}"
        );
        assert!(
            recovered.starts_with("Fix the flag"),
            "on top of the claim-time task:\n{recovered}"
        );
    }
}
