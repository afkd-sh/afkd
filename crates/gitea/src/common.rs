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

use afkd_engine::log::RunFileTee;
use afkd_engine::logclock::LogClock;
use afkd_engine::runname::{run_name, RunKind};

use crate::client::{GiteaClient, GiteaError, Issue, Repo};
use crate::settings::{GiteaConfig, LifecycleAction};

/// The in-progress label the claim adds (and `on_fail` removes by id). A fixed
/// internal name, like Trello's `[afkd-claim]` marker (ADR-0031).
pub const CLAIMED_LABEL: &str = "afkd/claimed";

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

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
/// Env var carrying the per-run scratch directory location to the worker child.
pub const ENV_SCRATCH_DIR: &str = "AFKD_SCRATCH_DIR";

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
/// `<scratch_root>/<name>.log` (a **sibling** of the run dir, never nested) and installs
/// it into the per-service tee; [`Drop`] clears the tee so the handle is closed at
/// attempt end even on a fault. A no-op when no tee is wired (interactive/`validate`/
/// `doctor`) or the file cannot be created (best-effort — a run is never faulted by a
/// missing transcript).
pub struct RunFileLog<'a>(Option<&'a RunFileTee>);

impl<'a> RunFileLog<'a> {
    /// Open and install this attempt's `<name>.log` into `tee`, if a tee is wired.
    pub fn open(tee: Option<&'a Arc<RunFileTee>>, scratch_root: &Path, name: &str) -> Self {
        if let Some(tee) = tee {
            let path = scratch_root.join(format!("{name}.log"));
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
pub fn apply_actions(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    actions: &[LifecycleAction],
    me: &str,
) -> Result<(), GiteaError> {
    for action in actions {
        do_action(client, repo, index, action, me)?;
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
/// keeps it. The claim runs in the drive loop **before** `on_pick`.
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
        if let Some(id) = client.label_id(repo, CLAIMED_LABEL)? {
            let _ = client.remove_label(repo, index, &id);
        }
        let _ = client.patch_assignees(repo, index, &[]);
        Ok(false)
    }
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
        do_action(&c, &repo(), 7, &LifecycleAction::Close, "me").unwrap();
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, crate::client::Action::State { state, .. } if state == "closed")));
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
}
