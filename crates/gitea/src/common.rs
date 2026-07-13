//! Drive scaffolding shared by both Gitea triggers (ADR-0031): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GiteaClient`] seam, and the native assignee + `afkd/claimed`-label claim with
//! its pure race decision.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic;
//! everything here is identical between them and so lives in one place.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use afkd_engine::log::RunFileTee;
use afkd_engine::logclock::LogClock;
use afkd_engine::run_ref;
use afkd_engine::runname::{run_name, RunKind};
use afkd_engine::step::RunFacts;

use crate::client::{GiteaClient, GiteaError, Issue, IssueComment, Repo};
use crate::settings::{GiteaConfig, LifecycleAction};

/// The in-progress label the claim adds (and `on_fail` removes by id). A fixed
/// internal name, like Trello's `[afkd-claim]` marker (ADR-0031).
pub const CLAIMED_LABEL: &str = "afkd/claimed";

/// The label the trigger adds when a run **parks** an issue awaiting human input
/// (the clarification gate), and removes again on the next claim. A fixed
/// internal name, sibling of [`CLAIMED_LABEL`]: the trigger manages it itself so
/// the awaiting state stays authoritative regardless of any user
/// `on_needs_input` actions.
pub const AWAITING_LABEL: &str = "afkd/awaiting-reply";

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

/// The per-run transcript afkd writes inside each attempt's run directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// Scratch-root-relative marker file an agent writes (via the `gitea` skill's
/// `ask` action) to request the run be parked pending human input. The workflow
/// gates on it to stop the run at the ask — `if run_cmd "test -f
/// $AFKD_SCRATCH_DIR/needs-input" { fail … }` — and the trigger then reads it to
/// **park** the issue rather than fail it (labels `afkd/awaiting-reply`,
/// unassigns), re-claiming once a human replies.
///
/// It lives in the attempt's scratch dir, which the agent reaches through
/// [`afkd_engine::context::ENV_SCRATCH_DIR`], for two reasons. The scratch dir is *outside* any
/// `in_worktree` copy, so agent, gate, and trigger name the same file whether the
/// run is in-repo or in a worktree the engine tears down. And it is minted fresh
/// per unit-attempt, so a marker can only ever speak for the attempt that wrote
/// it — there is no stale marker to park the next issue, and no cleanup step to
/// forget.
pub const NEEDS_INPUT_FILE: &str = "needs-input";

/// The scratch sub-location holding the bare issue number (issue trigger), so the
/// bundled skills can find which issue a run belongs to.
pub const ISSUE_DIR: &str = "issue";
/// The scratch sub-location holding the bare PR number (PR-review trigger).
pub const PR_DIR: &str = "pr";
/// The file under [`ISSUE_DIR`]/[`PR_DIR`] holding the bare number.
pub const NUMBER_FILE: &str = "number";

/// Env var carrying the personal access token to the worker child.
pub const ENV_TOKEN: &str = "GITEA_TOKEN";
/// Env var carrying the instance base URL to the worker child.
pub const ENV_BASE_URL: &str = "GITEA_BASE_URL";
/// Env var carrying the active repository (`owner/name`) to the worker child.
pub const ENV_REPO: &str = "GITEA_REPO";
/// Env var carrying the active issue number to the worker child.
pub const ENV_ISSUE_NUMBER: &str = "GITEA_ISSUE_NUMBER";
/// Env var carrying the active PR number to the worker child.
pub const ENV_PR_NUMBER: &str = "GITEA_PR_NUMBER";
/// Env var carrying the active PR's head branch to the worker child.
pub const ENV_PR_BRANCH: &str = "GITEA_PR_BRANCH";

/// The credentials merged into every run's environment: the token and base URL
/// (the repo + number are per-unit and merged at run time). Built once from
/// `cfg` at trigger construction, mirroring Trello's `creds_env`.
pub fn creds_env(cfg: &GiteaConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
    env.insert(ENV_BASE_URL.to_string(), cfg.base_url.clone());
    env
}

/// The in-flight key for a unit: `owner/name#number`, unique across an org's repos.
pub fn unit_key(repo: &Repo, number: u64) -> String {
    format!("{}#{number}", repo.full_name())
}

/// Lock a mutex, recovering the guard if a previous holder panicked (the guarded
/// state is plain data, so a poisoned lock carries no torn invariant). Used by the
/// triggers' test doubles to serialize their scripted state.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Mint the per-attempt run name for a unit-driven fire (ADR-0050 §5): the
/// `<yymmdd>-<hhmmss>-<kind>-<id>-<attempt>` grammar off `clock`, with the same-second
/// conflict rule stat-ing candidate dirs under `scratch_root`. `id` is the bare
/// issue/pr number (already filesystem-safe); `kind` is the per-trigger constant.
pub fn unit_run_name(
    clock: &dyn LogClock,
    scratch_root: &Path,
    kind: &'static str,
    id: String,
    attempt: u32,
) -> String {
    run_name(
        clock.now_local(),
        &RunKind::Unit { kind, id, attempt },
        |candidate| scratch_root.join(candidate).exists(),
    )
}

/// A per-attempt file-log guard (ADR-0050 §3/§4): [`open`](Self::open) creates
/// `<scratch_root>/<name>/run.log` (*inside* the run dir the caller has just prepared)
/// and installs it into the per-service tee; [`Drop`] clears the tee so the handle is
/// closed at attempt end even on a fault. A no-op when no tee is wired (the `validate`/`doctor`
/// build, which never fires) or the file cannot be created (best-effort — a run is never
/// faulted by a missing transcript).
pub struct RunFileLog<'a>(Option<&'a RunFileTee>);

impl<'a> RunFileLog<'a> {
    /// Open and install this attempt's `run.log` into `tee`, if a tee is wired.
    pub fn open(tee: Option<&'a Arc<RunFileTee>>, scratch_root: &Path, name: &str) -> Self {
        if let Some(tee) = tee {
            let path = scratch_root.join(name).join(RUN_LOG_FILE);
            if let Ok(file) = std::fs::File::create(&path) {
                tee.install(Box::new(file));
                return Self(Some(tee));
            }
        }
        Self(None)
    }
}

impl Drop for RunFileLog<'_> {
    fn drop(&mut self) {
        if let Some(tee) = self.0 {
            tee.clear();
        }
    }
}

/// Render a caught panic payload as a readable line. Rust's common panic payloads
/// are `&str` / `String`; anything else falls back to a generic note.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Run a lifecycle moment's actions in order, stopping at the first failure.
/// Returns the first error so the caller can log it (the caller treats any error
/// as "this moment did not fully apply").
///
/// `facts` are the [`RunFacts`] the run that just finished produced (duration,
/// cost, turns, tokens, outcome) — the terminal `on_done`/`on_fail` dispatch hands
/// them in so an action can read what the run actually did. The pre-run `on_claim`
/// dispatch (no run yet) passes [`RunFacts::none`]. A `comment` action interpolates
/// its `@{run:…}` references against them in [`do_action`] (ADR-0064).
pub fn apply_actions(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    actions: &[LifecycleAction],
    me: &str,
    facts: &RunFacts,
) -> Result<(), GiteaError> {
    for action in actions {
        do_action(client, repo, index, action, me, facts)?;
    }
    Ok(())
}

/// Carry out one (already-flattened) lifecycle action against an issue/PR.
///
/// `LabelRemove` resolves the name to its id and removes by id (**never** the
/// all-clearing bare `…/labels` path — ADR-0031); a name that resolves to no id
/// is a no-op (nothing to remove).
pub fn do_action(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    action: &LifecycleAction,
    me: &str,
    facts: &RunFacts,
) -> Result<(), GiteaError> {
    match action {
        LifecycleAction::AssignMe => client
            .patch_assignees(repo, index, &[me.to_string()])
            .map(|_| ()),
        LifecycleAction::Unassign => client.patch_assignees(repo, index, &[]).map(|_| ()),
        LifecycleAction::LabelAdd(name) => client.add_label(repo, index, name),
        LifecycleAction::LabelRemove(name) => match client.label_id(repo, name)? {
            Some(id) => client.remove_label(repo, index, &id),
            None => Ok(()),
        },
        LifecycleAction::Close => client.set_state(repo, index, "closed"),
        // Interpolate `@{run:…}` against the finishing run's facts (ADR-0064). The
        // settings parser has already proven every reference legal for this moment.
        LifecycleAction::Comment(text) => {
            client.post_comment(repo, index, &run_ref::substitute(text, facts))
        }
    }
}

/// The pure claim decision: we won iff the re-read shows us assigned and **no**
/// rival assignee landed. Gitea serializes assignee writes server-side, so the
/// re-read after the claim `PATCH` reflects whoever wrote last.
pub fn won_claim(issue: &Issue, me: &str) -> bool {
    let mine = issue.assignees.iter().any(|u| u.login == me);
    let rival = issue.assignees.iter().any(|u| u.login != me);
    mine && !rival
}

/// Claim issue/PR `index` for `me`: assign + add the `afkd/claimed` label, then
/// re-read and decide via [`won_claim`]. Returns whether we won. On a lost race
/// the claim is released (remove the label by id + clear assignees) so the rival
/// keeps it. The claim runs in the drive loop **before** `on_claim`.
pub fn claim_issue(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<bool, GiteaError> {
    client.patch_assignees(repo, index, &[me.to_string()])?;
    client.add_label(repo, index, CLAIMED_LABEL)?;
    let issue = client.get_issue(repo, index)?;
    if won_claim(&issue, me) {
        Ok(true)
    } else {
        // Lost the race: release our claim so the winner is undisturbed.
        release_claim(client, repo, index);
        Ok(false)
    }
}

/// Release afkd's claim on an issue/PR: remove the `afkd/claimed` label and clear the
/// assignees. Best-effort (a partial release is no worse than the leaked claim it
/// undoes). Shared by the lost-race branch of [`claim_issue`] and the startup
/// stale-claim reaper (ADR-0059), which releases a crashed run's leftover claims so
/// the unit is retried from the top.
pub fn release_claim(client: &dyn GiteaClient, repo: &Repo, index: u64) {
    if let Ok(Some(id)) = client.label_id(repo, CLAIMED_LABEL) {
        let _ = client.remove_label(repo, index, &id);
    }
    let _ = client.patch_assignees(repo, index, &[]);
}

/// Park issue/PR `index` awaiting human input: add [`AWAITING_LABEL`], remove
/// [`CLAIMED_LABEL`] (by id — never the all-clearing bare path), and clear
/// assignees. This releases the issue to a human **without closing it**, the
/// mirror image of [`claim_issue`]. Best-effort in order: the first error is
/// returned for the caller to log.
pub fn park_issue(client: &dyn GiteaClient, repo: &Repo, index: u64) -> Result<(), GiteaError> {
    client.add_label(repo, index, AWAITING_LABEL)?;
    if let Some(id) = client.label_id(repo, CLAIMED_LABEL)? {
        client.remove_label(repo, index, &id)?;
    }
    client.patch_assignees(repo, index, &[])?;
    Ok(())
}

/// The watermark: the newest `updated_at` among the bot's **own** comments, or
/// `None` when the bot has said nothing yet (every human comment then counts as
/// new). The comment-only analogue of the PR trigger's `pr_watermark`.
pub fn comment_watermark(comments: &[IssueComment], me: &str) -> Option<SystemTime> {
    comments
        .iter()
        .filter(|c| c.user.login == me)
        .map(|c| c.updated_at)
        .max()
}

/// Whether `comments` carry a human comment newer than the bot's last word — the
/// signal that a parked issue's question has been answered and it may be
/// re-claimed. Mirrors the PR trigger's `pr_has_new_feedback` over issue comments
/// only (no reviews).
pub fn has_new_human_comment(comments: &[IssueComment], me: &str) -> bool {
    let watermark = comment_watermark(comments, me);
    comments
        .iter()
        .any(|c| c.user.login != me && watermark.is_none_or(|w| c.updated_at > w))
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::{MockClient, User};

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    #[test]
    fn won_claim_requires_us_and_no_rival() {
        let mk = |logins: &[&str]| Issue {
            number: 1,
            title: String::new(),
            body: String::new(),
            state: "open".into(),
            labels: Vec::new(),
            assignees: logins
                .iter()
                .map(|l| User {
                    login: l.to_string(),
                })
                .collect(),
        };
        assert!(won_claim(&mk(&["me"]), "me"));
        assert!(!won_claim(&mk(&["rival"]), "me"));
        assert!(!won_claim(&mk(&["me", "rival"]), "me"));
        assert!(!won_claim(&mk(&[]), "me"));
    }

    #[test]
    fn claim_wins_when_unrivalled() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        assert!(claim_issue(&c, &repo(), 7, "me").unwrap());
        assert_eq!(c.assignees_of(7), vec!["me".to_string()]);
        assert!(c.has_label(7, CLAIMED_LABEL));
    }

    #[test]
    fn claim_loses_to_a_concurrent_rival_and_releases() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.rival_claims_next("rival");
        assert!(!claim_issue(&c, &repo(), 7, "me").unwrap());
        // We released the claim label on the way out (by id).
        assert!(!c.has_label(7, CLAIMED_LABEL));
    }

    #[test]
    fn do_action_label_remove_resolves_to_an_id() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/claimed"]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::LabelRemove("afkd/claimed".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        // The recorded action names the label id, never the all-clearing bare path.
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, crate::client::Action::Unlabel { .. })));
        assert!(!c.has_label(7, "afkd/claimed"));
    }

    #[test]
    fn do_action_label_remove_is_a_no_op_when_the_name_has_no_id() {
        // A LabelRemove for a name that resolves to no id is a no-op (nothing to remove) —
        // never the all-clearing bare `…/labels` path (ADR-0031). Here the label was never
        // defined, so `label_id` returns `None` and no removal is recorded.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::LabelRemove("afkd/absent".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, crate::client::Action::Unlabel { .. })),
            "an unresolved label name removes nothing"
        );
    }

    #[test]
    fn panic_message_renders_non_string_payloads() {
        // The common `&str`/`String` panic payloads render verbatim; any other payload type
        // (here an `i32`) falls back to the generic note rather than being lost.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_string()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }

    #[test]
    fn do_action_close_sets_state_closed() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Close,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, crate::client::Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn do_action_comment_posts_the_text() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Comment("handled by afkd".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(
            |a| matches!(a, crate::client::Action::Comment { body, .. } if body == "handled by afkd")
        ));
    }

    #[test]
    fn do_action_comment_substitutes_run_facts() {
        // The primary run-end proof (ADR-0064): a `@{run:…}` comment posts the rendered
        // facts — `format_duration` output, `$<2dp>`, and the bare turn count.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        let facts = RunFacts {
            outcome: afkd_engine::signal::Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
        };
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Comment(
                "done in @{run:duration} — @{run:cost}, @{run:turns} turns".into(),
            ),
            "me",
            &facts,
        )
        .unwrap();
        assert!(
            c.actions().iter().any(|a| matches!(
                a,
                crate::client::Action::Comment { body, .. }
                    if body == "done in 5.00s — $1.50, 3 turns"
            )),
            "{:?}",
            c.actions()
        );
    }

    #[test]
    fn do_action_comment_renders_absent_turns_as_zero() {
        // A run with no agent (no confirmed turn count) honestly renders `0`.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Comment("@{run:turns} turns".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(
            |a| matches!(a, crate::client::Action::Comment { body, .. } if body == "0 turns")
        ));
    }

    #[test]
    fn apply_actions_stops_at_the_first_failure() {
        // A lifecycle moment's actions run in order; the first failure aborts the
        // rest and is returned, so a half-applied moment is surfaced (not silently
        // finished). Here the label add fails, so the following Close never runs.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.fail("add label");
        let err = apply_actions(
            &c,
            &repo(),
            7,
            &[
                LifecycleAction::LabelAdd("afkd/claimed".into()),
                LifecycleAction::Close,
            ],
            "me",
            &RunFacts::none(),
        )
        .expect_err("the failing label add aborts the moment");
        assert_eq!(err.stage(), "add label");
        // The Close after the failed action never ran (no state change recorded).
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, crate::client::Action::State { .. })),
            "actions after the first failure are not applied"
        );
    }

    #[test]
    fn park_adds_awaiting_removes_claimed_and_unassigns() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready", "afkd/claimed"]);
        c.patch_assignees(&repo(), 7, &["me".into()]).unwrap();

        park_issue(&c, &repo(), 7).unwrap();

        assert!(c.has_label(7, AWAITING_LABEL));
        assert!(!c.has_label(7, CLAIMED_LABEL));
        assert!(c.has_label(7, "afkd/ready"), "the source label is kept");
        assert!(c.assignees_of(7).is_empty());
    }

    fn comment(id: u64, author: &str, secs: u64) -> IssueComment {
        IssueComment {
            id,
            body: format!("comment {id}"),
            user: User {
                login: author.to_string(),
            },
            updated_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
        }
    }

    #[test]
    fn watermark_is_the_newest_of_the_bots_own_comments() {
        let comments = [comment(1, "human", 100), comment(2, "me", 200)];
        assert_eq!(
            comment_watermark(&comments, "me"),
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(200))
        );
        // With nothing said by the bot, there is no watermark.
        assert_eq!(comment_watermark(&[comment(1, "human", 100)], "me"), None);
    }

    #[test]
    fn new_human_comment_only_when_one_postdates_the_bots_last_word() {
        // Human spoke after the bot's question → answered, re-claimable.
        assert!(has_new_human_comment(
            &[comment(1, "me", 100), comment(2, "human", 200)],
            "me"
        ));
        // The bot replied last; nothing newer arrived → still waiting.
        assert!(!has_new_human_comment(
            &[comment(1, "human", 100), comment(2, "me", 200)],
            "me"
        ));
        // Bot never spoke but a human has → counts as new (first round).
        assert!(has_new_human_comment(&[comment(1, "human", 100)], "me"));
        // Silence is not an answer.
        assert!(!has_new_human_comment(&[comment(1, "me", 100)], "me"));
    }
}
