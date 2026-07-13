//! Drive scaffolding shared by both GitLab triggers (ADR-0041): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GitlabClient`] seam, and the native assignee + `afkd::claimed`-label claim with
//! its pure race decision.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic
//! and the [`ItemKind`] they act on (issues vs. merge requests); everything here is
//! identical between them and so lives in one place.
//!
//! GitLab's identity is an id **and** a username: the claim writes and compares
//! numeric assignee ids ([`won_claim`]), while the `author_me` filter and the
//! note-author watermark (in the triggers) compare usernames. This is the one deep
//! divergence from Gitea's login-only `me: &str`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use afkd_engine::log::RunFileTee;
use afkd_engine::logclock::LogClock;
use afkd_engine::run_ref;
use afkd_engine::runname::{run_name, RunKind};
use afkd_engine::step::RunFacts;

use crate::client::{GitlabClient, GitlabError, ItemKind, Project, User};
use crate::settings::{GitlabConfig, LifecycleAction};

/// The in-progress label the claim adds (and `on_fail` removes by name). A fixed
/// internal name, like Gitea's `afkd/claimed` marker (ADR-0041). GitLab labels are
/// commonly scoped, so this uses the `::` convention.
pub const CLAIMED_LABEL: &str = "afkd::claimed";

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

/// The per-run transcript afkd writes inside each attempt's run directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// The scratch sub-location holding the bare issue iid (issue trigger).
pub const ISSUE_DIR: &str = "issue";
/// The scratch sub-location holding the bare MR iid (MR-review trigger).
pub const MR_DIR: &str = "mr";
/// The file under [`ISSUE_DIR`]/[`MR_DIR`] holding the bare number.
pub const NUMBER_FILE: &str = "number";

/// Env var carrying the personal/project access token to the worker child.
pub const ENV_TOKEN: &str = "GITLAB_TOKEN";
/// Env var carrying the instance base URL to the worker child.
pub const ENV_BASE_URL: &str = "GITLAB_BASE_URL";
/// Env var carrying the active project (raw setting) to the worker child.
pub const ENV_PROJECT: &str = "GITLAB_PROJECT";
/// Env var carrying the active issue iid to the worker child.
pub const ENV_ISSUE_NUMBER: &str = "GITLAB_ISSUE_NUMBER";
/// Env var carrying the active MR iid to the worker child.
pub const ENV_MR_NUMBER: &str = "GITLAB_MR_NUMBER";
/// Env var carrying the active MR's source branch to the worker child.
pub const ENV_MR_BRANCH: &str = "GITLAB_MR_BRANCH";

/// The credentials merged into every run's environment: the token and base URL
/// (the project + number are per-unit and merged at run time). Built once from
/// `cfg` at trigger construction, mirroring Gitea's `creds_env`.
pub fn creds_env(cfg: &GitlabConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
    env.insert(ENV_BASE_URL.to_string(), cfg.base_url.clone());
    env
}

/// The in-flight key for a unit: `project#iid`.
pub fn unit_key(project: &Project, iid: u64) -> String {
    format!("{}#{iid}", project.raw())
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
/// issue/mr number (already filesystem-safe); `kind` is the per-trigger constant.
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
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    actions: &[LifecycleAction],
    me: &User,
    facts: &RunFacts,
) -> Result<(), GitlabError> {
    for action in actions {
        do_action(client, project, kind, iid, action, me, facts)?;
    }
    Ok(())
}

/// Carry out one (already-flattened) lifecycle action against an issue/MR.
///
/// `LabelRemove` removes the single named label via `remove_labels` (**never** an
/// all-clearing path — GitLab has none); no name→id lookup is needed. `Close` uses
/// the `close` state event.
pub fn do_action(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    action: &LifecycleAction,
    me: &User,
    facts: &RunFacts,
) -> Result<(), GitlabError> {
    match action {
        LifecycleAction::AssignMe => client.set_assignees(project, kind, iid, &[me.id]),
        LifecycleAction::Unassign => client.set_assignees(project, kind, iid, &[]),
        LifecycleAction::LabelAdd(name) => client.add_label(project, kind, iid, name),
        LifecycleAction::LabelRemove(name) => client.remove_label(project, kind, iid, name),
        LifecycleAction::Close => client.set_state(project, kind, iid, "close"),
        // Interpolate `@{run:…}` against the finishing run's facts (ADR-0064). The
        // settings parser has already proven every reference legal for this moment.
        LifecycleAction::Comment(text) => {
            client.post_comment(project, kind, iid, &run_ref::substitute(text, facts))
        }
    }
}

/// The pure claim decision: we won iff the re-read shows us assigned (by **id**)
/// and **no** rival assignee landed. GitLab serializes assignee writes server-side,
/// so the re-read after the claim `PUT` reflects whoever wrote last.
pub fn won_claim(assignees: &[User], me: &User) -> bool {
    let mine = assignees.iter().any(|u| u.id == me.id);
    let rival = assignees.iter().any(|u| u.id != me.id);
    mine && !rival
}

/// Claim item `iid` (of `kind`) for `me`: assign us + add the `afkd::claimed`
/// label, then re-read the assignees and decide via [`won_claim`]. Returns whether
/// we won. On a lost race the claim is released (remove the label by name + clear
/// assignees) so the rival keeps it. The claim runs in the drive loop **before**
/// `on_claim`.
pub fn claim_item(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
) -> Result<bool, GitlabError> {
    client.set_assignees(project, kind, iid, &[me.id])?;
    client.add_label(project, kind, iid, CLAIMED_LABEL)?;
    let assignees = client.get_assignees(project, kind, iid)?;
    if won_claim(&assignees, me) {
        Ok(true)
    } else {
        // Lost the race: release our claim so the winner is undisturbed.
        release_claim(client, project, kind, iid);
        Ok(false)
    }
}

/// Release afkd's claim on an issue/MR: remove the `afkd::claimed` label (by name) and
/// clear the assignees. Best-effort (a partial release is no worse than the leaked claim
/// it undoes). Shared by the lost-race branch of [`claim_item`] and the startup
/// stale-claim reaper (ADR-0059), which releases a crashed run's leftover claims so the
/// unit is retried from the top.
pub fn release_claim(client: &dyn GitlabClient, project: &Project, kind: ItemKind, iid: u64) {
    let _ = client.remove_label(project, kind, iid, CLAIMED_LABEL);
    let _ = client.set_assignees(project, kind, iid, &[]);
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::MockClient;

    fn project() -> Project {
        Project::new("group/widgets")
    }

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
        }
    }

    #[test]
    fn panic_message_renders_string_and_non_string_payloads() {
        // The `&str` and `String` payloads are rendered verbatim; anything else
        // (a caught panic with a typed payload) falls back to the generic note.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_string()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }

    #[test]
    fn won_claim_requires_us_and_no_rival() {
        let mk = |ids: &[u64]| {
            ids.iter()
                .map(|id| User {
                    id: *id,
                    username: String::new(),
                })
                .collect::<Vec<_>>()
        };
        assert!(won_claim(&mk(&[1]), &me()));
        assert!(!won_claim(&mk(&[99]), &me()));
        assert!(!won_claim(&mk(&[1, 99]), &me()));
        assert!(!won_claim(&mk(&[]), &me()));
    }

    #[test]
    fn claim_wins_when_unrivalled() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        assert!(claim_item(&c, &project(), ItemKind::Issue, 7, &me()).unwrap());
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![1]);
        assert!(c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
    }

    #[test]
    fn claim_loses_to_a_concurrent_rival_and_releases() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.rival_claims_next(99);
        assert!(!claim_item(&c, &project(), ItemKind::Issue, 7, &me()).unwrap());
        // We released the claim label on the way out (by name) and cleared ours.
        assert!(!c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
        assert!(c.assignee_ids(ItemKind::Issue, 7).is_empty());
    }

    #[test]
    fn do_action_label_remove_removes_by_name() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::claimed"]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::LabelRemove("afkd::claimed".into()),
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::Unlabel { name, .. } if name == "afkd::claimed"
        )));
        assert!(!c.has_label(ItemKind::Issue, 7, "afkd::claimed"));
    }

    #[test]
    fn do_action_close_sets_the_close_state_event() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::Close,
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::State { event, .. } if event == "close"
        )));
    }

    #[test]
    fn do_action_comment_posts_the_text_on_the_kind() {
        let c = MockClient::new(1, "me");
        c.add_mr(3, 1, "me", "topic");
        do_action(
            &c,
            &project(),
            ItemKind::MergeRequest,
            3,
            &LifecycleAction::Comment("handled by afkd".into()),
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::Comment { kind: ItemKind::MergeRequest, body, .. }
                if body == "handled by afkd"
        )));
    }

    #[test]
    fn do_action_comment_substitutes_run_facts() {
        // A `@{run:…}` comment posts the rendered facts at run end (ADR-0064).
        let c = MockClient::new(1, "me");
        c.add_mr(3, 1, "me", "topic");
        let facts = RunFacts {
            outcome: afkd_engine::signal::Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
        };
        do_action(
            &c,
            &project(),
            ItemKind::MergeRequest,
            3,
            &LifecycleAction::Comment(
                "done in @{run:duration} — @{run:cost}, @{run:turns} turns".into(),
            ),
            &me(),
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
}
