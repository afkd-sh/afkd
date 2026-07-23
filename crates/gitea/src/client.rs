//! The mockable Gitea client seam both triggers drive, the plain value types it
//! exchanges, the typed [`GiteaError`], the **real [`Gitea`] HTTP client** over the
//! `/api/v1` surface, and a `#[cfg(test)]` in-memory `MockClient` for offline tests.
//!
//! All Gitea-specific knowledge lives here — every `/api/v1` endpoint path, every
//! request payload, the `Authorization: token <PAT>` auth, and the RFC-3339 +
//! JSON parsing — so the version-drift blast radius is **one file** (ADR-0031,
//! "API paths isolated in `client.rs`, each cited to its source"). Each endpoint
//! carries a citing comment to docs.gitea.com so a drift fix is a one-place edit.
//!
//! The seam ([`GiteaClient`]) carries only what the triggers need, **by meaning**
//! (resolve the current user, list issues/PRs, claim by assignee/label, read
//! comments/reviews) — the REST shape stays confined to the [`Gitea`] adapter.
//! The blocking [`ureq`] client matches afkd's threads/sync runtime (no async);
//! the response *parsing* is split into pure functions ([`parse_issues`] and
//! friends, [`parse_rfc3339`]) that are unit-tested with no network. The HTTP
//! layer itself is exercised only against a loopback `Stub` (no external host).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use thiserror::Error;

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

    /// The `"owner/name"` rendering (the `GITEA_REPO` env value the run carries).
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A Gitea user, identified by login. The PAT's own login (from
/// [`GiteaClient::current_user`]) is the claim identity and the `author_me` filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The user's login handle.
    pub login: String,
}

/// A repository label: a name and the numeric id needed to remove it from an issue
/// (the bare `DELETE …/labels` clears *all* labels, so removal must name the id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// The label's stable numeric id.
    pub id: u64,
    /// The label's display name (e.g. `afkd/claimed`).
    pub name: String,
}

/// An issue: the unit of work the issue trigger turns into a run. Gitea models a
/// PR as an issue too, so the claim fields (`assignees`/`labels`) apply to both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The per-repo issue number (`{index}`), the natural work-unit id.
    pub number: u64,
    /// The issue title (the first line of the task brief).
    pub title: String,
    /// The issue body (the task brief; empty when absent).
    pub body: String,
    /// The issue state (`open`/`closed`).
    pub state: String,
    /// The labels currently on the issue.
    pub labels: Vec<Label>,
    /// The users currently assigned to the issue.
    pub assignees: Vec<User>,
}

impl Issue {
    /// Whether the issue carries a label named `name`.
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|l| l.name == name)
    }

    /// Whether `login` is one of the issue's assignees. The assignment-gated
    /// eligibility fallback used when a repo does not define the source label.
    pub(crate) fn assigned_to(&self, login: &str) -> bool {
        self.assignees.iter().any(|u| u.login == login)
    }
}

/// A pull request: the unit of work the PR-review trigger iterates. `head_branch`
/// is threaded into the run so a prompted `git fetch`/checkout reconstructs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// The per-repo PR number (`{index}`).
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

/// A top-level issue/PR discussion comment, with its author and last-update time
/// (the `updated_at` the watermark compares).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueComment {
    /// The comment's stable id.
    pub id: u64,
    /// The comment body.
    pub body: String,
    /// The comment author.
    pub user: User,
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

/// A failure reaching Gitea, tagged with the stage it struck so a swallowed poll
/// error logs *where* it happened (mirroring `crates/trello`'s `BoardError`).
#[derive(Debug, Error)]
pub enum GiteaError {
    /// The forge answered with a non-success HTTP status.
    #[error("gitea {stage}: forge returned status {status}")]
    Status {
        /// The stage of work the call belonged to (e.g. `list issues`).
        stage: &'static str,
        /// The HTTP status code returned.
        status: u16,
    },
    /// The request never produced a response (connection/transport failure).
    #[error("gitea {stage}: no response ({reason})")]
    Transport {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable transport reason (built URL-free, so no token leaks).
        reason: String,
    },
    /// The response body could not be decoded into the expected shape.
    #[error("gitea {stage}: undecodable response ({reason})")]
    Decode {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable decode reason.
        reason: String,
    },
}

impl GiteaError {
    /// The stage label this error was tagged with (for swallowed-poll logging).
    pub fn stage(&self) -> &'static str {
        match self {
            GiteaError::Status { stage, .. }
            | GiteaError::Transport { stage, .. }
            | GiteaError::Decode { stage, .. } => stage,
        }
    }
}

/// The Gitea operations the triggers need, by meaning (not by REST shape).
///
/// `Send + Sync` because each trigger shares one client across its poll loop and
/// the background unit threads it launches.
pub trait GiteaClient: Send + Sync {
    /// Resolve the authenticated user (the PAT's own login) — `GET /user`.
    fn current_user(&self) -> Result<User, GiteaError>;

    /// List an org's repositories — `GET /orgs/{org}/repos`.
    fn org_repos(&self, org: &str) -> Result<Vec<Repo>, GiteaError>;

    /// List issues in `repo` filtered by `state` and (comma-separated) `labels` —
    /// `GET /repos/{o}/{r}/issues?type=issues&state&labels`.
    fn list_issues(&self, repo: &Repo, state: &str, labels: &str)
        -> Result<Vec<Issue>, GiteaError>;

    /// List the open pull requests of `repo` —
    /// `GET /repos/{o}/{r}/pulls?state=open`.
    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GiteaError>;

    /// Read one issue (the claim re-read) — `GET /repos/{o}/{r}/issues/{index}`.
    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GiteaError>;

    /// Replace an issue's assignees — `PATCH /repos/{o}/{r}/issues/{index}`.
    fn patch_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<Issue, GiteaError>;

    /// Set an issue's state (`open`/`closed`) —
    /// `PATCH /repos/{o}/{r}/issues/{index}`.
    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GiteaError>;

    /// Resolve a label name to its id — `GET /repos/{o}/{r}/labels`.
    fn label_id(&self, repo: &Repo, name: &str) -> Result<Option<String>, GiteaError>;

    /// Add a label (by name) to an issue —
    /// `POST /repos/{o}/{r}/issues/{index}/labels`.
    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GiteaError>;

    /// Remove one label (by id) from an issue —
    /// `DELETE /repos/{o}/{r}/issues/{index}/labels/{id}`.
    fn remove_label(&self, repo: &Repo, index: u64, id: &str) -> Result<(), GiteaError>;

    /// List an issue/PR's top-level comments —
    /// `GET /repos/{o}/{r}/issues/{index}/comments`.
    fn list_issue_comments(&self, repo: &Repo, index: u64)
        -> Result<Vec<IssueComment>, GiteaError>;

    /// Post a literal comment on an issue/PR —
    /// `POST /repos/{o}/{r}/issues/{index}/comments`.
    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GiteaError>;

    /// List a PR's reviews — `GET /repos/{o}/{r}/pulls/{index}/reviews`.
    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GiteaError>;
}

/// Sharing a client behind an [`Arc`](std::sync::Arc) keeps it a [`GiteaClient`],
/// so a caller can retain a handle while also handing a trigger a boxed client.
impl<T: GiteaClient> GiteaClient for std::sync::Arc<T> {
    fn current_user(&self) -> Result<User, GiteaError> {
        (**self).current_user()
    }
    fn org_repos(&self, org: &str) -> Result<Vec<Repo>, GiteaError> {
        (**self).org_repos(org)
    }
    fn list_issues(
        &self,
        repo: &Repo,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GiteaError> {
        (**self).list_issues(repo, state, labels)
    }
    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GiteaError> {
        (**self).list_open_pulls(repo)
    }
    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GiteaError> {
        (**self).get_issue(repo, index)
    }
    fn patch_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<Issue, GiteaError> {
        (**self).patch_assignees(repo, index, assignees)
    }
    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GiteaError> {
        (**self).set_state(repo, index, state)
    }
    fn label_id(&self, repo: &Repo, name: &str) -> Result<Option<String>, GiteaError> {
        (**self).label_id(repo, name)
    }
    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GiteaError> {
        (**self).add_label(repo, index, name)
    }
    fn remove_label(&self, repo: &Repo, index: u64, id: &str) -> Result<(), GiteaError> {
        (**self).remove_label(repo, index, id)
    }
    fn list_issue_comments(
        &self,
        repo: &Repo,
        index: u64,
    ) -> Result<Vec<IssueComment>, GiteaError> {
        (**self).list_issue_comments(repo, index)
    }
    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GiteaError> {
        (**self).post_comment(repo, index, text)
    }
    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GiteaError> {
        (**self).list_pull_reviews(repo, index)
    }
}

/// The `/api/v1` path prefix every endpoint hangs off the configured base URL.
const API_V1: &str = "/api/v1";

/// How long a forge call waits to establish a connection before giving up. A
/// wedged socket must not park a unit thread forever (it would never reach the
/// in-flight slot release), so even the "healthy" budget is finite.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a forge call waits for the response (read/write) before giving up.
/// A stalled response degrades to a [`GiteaError::Transport`] the trigger's
/// wind-down already releases the slot past.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A [`GiteaClient`] backed by the Gitea `/api/v1` REST API.
pub struct Gitea {
    base: String,
    token: String,
    /// A timeout-configured agent: every call rides finite connect/read/write
    /// budgets so a wedged forge request becomes an error rather than a hang.
    agent: ureq::Agent,
}

impl Gitea {
    /// A client authenticating against `base_url` (the instance root, e.g.
    /// `https://gitea.example.com`) with `token` as `Authorization: token <PAT>`.
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_timeouts(
            base_url,
            token,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_READ_TIMEOUT,
        )
    }

    /// As [`new`](Self::new) but with explicit connect/read timeouts. Tests drive
    /// a short read timeout to prove a wedged request becomes an error quickly;
    /// production paths take the defaults. The `read` budget bounds the write side.
    pub fn with_timeouts(
        base_url: impl Into<String>,
        token: impl Into<String>,
        connect: Duration,
        read: Duration,
    ) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(connect)
            .timeout_read(read)
            .timeout_write(read)
            // Disable connection pooling. ureq clears a pooled socket's read
            // timeout in `Stream::reset` and only re-arms one for a fresh
            // connect or an overall `.timeout()` deadline — so a *recycled*
            // connection reads unbounded and one silent peer parks the thread
            // forever. With no idle pool every call is a fresh connect, which
            // arms `timeout_read` above, so the read budget holds on every
            // request (and peer-closed sockets are dropped, not left CLOSE-WAIT).
            .max_idle_connections(0)
            .build();
        Self {
            // Normalize the configured base at its one storage site: a trailing
            // slash or stray whitespace would otherwise ride into every
            // [`url`](Self::url). A trailing slash doubles the separator on the
            // wire — `…/gitea/` requests `/gitea//api/v1/…`, a bare host `//api/v1/…`
            // — and whitespace is worse: the padded string does not parse as a URL
            // at all (`invalid port number` on a `host:port` base, `invalid
            // international domain name` on a named one), so every call fails at
            // the transport layer until it is trimmed. Both siblings trim at the
            // same seam (`github_api_base`, `gitlab_api_base`) and nothing upstream
            // of here does it for gitea.
            base: base_url.into().trim().trim_end_matches('/').to_string(),
            token: token.into(),
            agent,
        }
    }

    /// The absolute URL for an `/api/v1`-relative `path`.
    fn url(&self, path: &str) -> String {
        format!("{}{API_V1}{path}", self.base)
    }

    /// GET `path` (relative to `/api/v1`) with token auth, returning the body text.
    fn get(&self, stage: &'static str, path: &str) -> Result<String, GiteaError> {
        let req = self
            .agent
            .get(&self.url(path))
            .set("Authorization", &self.auth_header());
        body(stage, req.call())
    }

    /// The `Authorization: token <PAT>` header value. Auth rides a header (never a
    /// URL query), so the token cannot leak through a transport-error URL.
    fn auth_header(&self) -> String {
        format!("token {}", self.token)
    }
}

/// Send a JSON `payload` as the request body with the right content type, mapping
/// the outcome onto a [`GiteaError`] and reading the body text. We serialize via
/// `serde_json` and `send_string` rather than ureq's `send_json` (which needs
/// ureq's `json` feature), keeping the dep set minimal.
fn send_json(
    stage: &'static str,
    req: ureq::Request,
    payload: &Value,
) -> Result<String, GiteaError> {
    let result = req
        .set("Content-Type", "application/json")
        .send_string(&payload.to_string());
    body(stage, result)
}

/// Execute a built request, mapping ureq's outcome onto a [`GiteaError`] and
/// reading the body text. Kept generic over the verb so each method reads as one
/// call.
fn body(
    stage: &'static str,
    result: Result<ureq::Response, ureq::Error>,
) -> Result<String, GiteaError> {
    match result {
        Ok(resp) => resp.into_string().map_err(|e| GiteaError::Decode {
            stage,
            reason: e.to_string(),
        }),
        Err(ureq::Error::Status(status, _)) => Err(GiteaError::Status { stage, status }),
        Err(ureq::Error::Transport(t)) => Err(GiteaError::Transport {
            stage,
            reason: transport_reason(&t),
        }),
    }
}

/// A transport failure's reason, built **without** the request URL — so even
/// though auth rides a header (not the URL), the diagnostic stays URL-free,
/// mirroring the Trello client's leak-proof transport reason.
fn transport_reason(t: &ureq::Transport) -> String {
    match t.message() {
        Some(message) => format!("{}: {message}", t.kind()),
        None => t.kind().to_string(),
    }
}

impl GiteaClient for Gitea {
    fn current_user(&self) -> Result<User, GiteaError> {
        let stage = "current user";
        // GET /api/v1/user → the authenticated user.
        let body = self.get(stage, "/user")?;
        parse_user(stage, &body)
    }

    fn org_repos(&self, org: &str) -> Result<Vec<Repo>, GiteaError> {
        let stage = "list org repos";
        // GET /api/v1/orgs/{org}/repos → the org's repositories.
        let body = self.get(stage, &format!("/orgs/{org}/repos"))?;
        parse_repos(stage, &body)
    }

    fn list_issues(
        &self,
        repo: &Repo,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GiteaError> {
        let stage = "list issues";
        // GET /api/v1/repos/{o}/{r}/issues?type=issues&state=&labels= → open issues
        // carrying the source label. `type=issues` excludes PRs (Gitea models them
        // as issues too).
        let req = self
            .agent
            .get(&self.url(&format!("/repos/{}/{}/issues", repo.owner, repo.name)))
            .set("Authorization", &self.auth_header())
            .query("type", "issues")
            .query("state", state)
            .query("labels", labels);
        let body = body(stage, req.call())?;
        parse_issues(stage, &body)
    }

    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GiteaError> {
        let stage = "list pulls";
        // GET /api/v1/repos/{o}/{r}/pulls?state=open → the repo's open PRs.
        let req = self
            .agent
            .get(&self.url(&format!("/repos/{}/{}/pulls", repo.owner, repo.name)))
            .set("Authorization", &self.auth_header())
            .query("state", "open");
        let body = body(stage, req.call())?;
        parse_pulls(stage, &body)
    }

    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GiteaError> {
        let stage = "get issue";
        // GET /api/v1/repos/{o}/{r}/issues/{index} → one issue (the claim re-read).
        let body = self.get(
            stage,
            &format!("/repos/{}/{}/issues/{index}", repo.owner, repo.name),
        )?;
        parse_issue(stage, &body)
    }

    fn patch_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<Issue, GiteaError> {
        let stage = "patch assignees";
        // PATCH /api/v1/repos/{o}/{r}/issues/{index} { assignees } → replace the
        // assignee set (Gitea serializes this server-side, so the re-read detects a
        // lost race).
        let req = self
            .agent
            .request(
                "PATCH",
                &self.url(&format!(
                    "/repos/{}/{}/issues/{index}",
                    repo.owner, repo.name
                )),
            )
            .set("Authorization", &self.auth_header());
        let body = send_json(stage, req, &json!({ "assignees": assignees }))?;
        parse_issue(stage, &body)
    }

    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GiteaError> {
        let stage = "set state";
        // PATCH /api/v1/repos/{o}/{r}/issues/{index} { state } → open→closed.
        let req = self
            .agent
            .request(
                "PATCH",
                &self.url(&format!(
                    "/repos/{}/{}/issues/{index}",
                    repo.owner, repo.name
                )),
            )
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "state": state })).map(|_| ())
    }

    fn label_id(&self, repo: &Repo, name: &str) -> Result<Option<String>, GiteaError> {
        let stage = "list labels";
        // GET /api/v1/repos/{o}/{r}/labels → resolve a label name to its id (the
        // id the by-id removal path needs).
        let body = self.get(
            stage,
            &format!("/repos/{}/{}/labels", repo.owner, repo.name),
        )?;
        Ok(parse_labels(stage, &body)?
            .into_iter()
            .find(|l| l.name == name)
            .map(|l| l.id.to_string()))
    }

    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GiteaError> {
        let stage = "add label";
        // POST /api/v1/repos/{o}/{r}/issues/{index}/labels { labels: [name] } →
        // add the label (Gitea accepts label names in the array).
        let req = self
            .agent
            .post(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/labels",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "labels": [name] })).map(|_| ())
    }

    fn remove_label(&self, repo: &Repo, index: u64, id: &str) -> Result<(), GiteaError> {
        let stage = "remove label";
        // DELETE /api/v1/repos/{o}/{r}/issues/{index}/labels/{id} → remove ONE
        // label by id (the bare `…/labels` path would clear all labels — ADR-0031).
        let req = self
            .agent
            .delete(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/labels/{id}",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        body(stage, req.call()).map(|_| ())
    }

    fn list_issue_comments(
        &self,
        repo: &Repo,
        index: u64,
    ) -> Result<Vec<IssueComment>, GiteaError> {
        let stage = "list comments";
        // GET /api/v1/repos/{o}/{r}/issues/{index}/comments → top-level discussion
        // comments (a PR is an issue, so its general comments live on this path).
        let body = self.get(
            stage,
            &format!(
                "/repos/{}/{}/issues/{index}/comments",
                repo.owner, repo.name
            ),
        )?;
        parse_comments(stage, &body)
    }

    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GiteaError> {
        let stage = "post comment";
        // POST /api/v1/repos/{o}/{r}/issues/{index}/comments { body } → a
        // top-level comment (a PR is an issue, so its comments live on this path).
        let req = self
            .agent
            .post(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/comments",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "body": text })).map(|_| ())
    }

    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GiteaError> {
        let stage = "list reviews";
        // GET /api/v1/repos/{o}/{r}/pulls/{index}/reviews → the PR's reviews.
        let body = self.get(
            stage,
            &format!("/repos/{}/{}/pulls/{index}/reviews", repo.owner, repo.name),
        )?;
        parse_reviews(stage, &body)
    }
}

// --- Pure parsing (no network): JSON shapes + RFC-3339 timestamps. -----------

fn decode(stage: &'static str, body: &str) -> Result<Value, GiteaError> {
    serde_json::from_str(body).map_err(|e| decode_err(stage, &e.to_string()))
}

fn decode_err(stage: &'static str, reason: &str) -> GiteaError {
    GiteaError::Decode {
        stage,
        reason: reason.to_string(),
    }
}

fn as_array<'a>(
    stage: &'static str,
    value: &'a Value,
    what: &str,
) -> Result<&'a Vec<Value>, GiteaError> {
    value
        .as_array()
        .ok_or_else(|| decode_err(stage, &format!("expected an array of {what}")))
}

/// Parse the `GET /user` response into a [`User`].
pub fn parse_user(stage: &'static str, body: &str) -> Result<User, GiteaError> {
    let value = decode(stage, body)?;
    value_to_user(&value).ok_or_else(|| decode_err(stage, "user missing login"))
}

/// Parse an org-repos array into [`Repo`]s (each `full_name` → `owner/name`).
pub(crate) fn parse_repos(stage: &'static str, body: &str) -> Result<Vec<Repo>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "repos")?
        .iter()
        .filter_map(|r| {
            let full = r.get("full_name").and_then(Value::as_str)?;
            Repo::parse(full)
        })
        .collect())
}

/// Parse an issues array into [`Issue`]s.
pub fn parse_issues(stage: &'static str, body: &str) -> Result<Vec<Issue>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "issues")?
        .iter()
        .filter_map(value_to_issue)
        .collect())
}

/// Parse a single-issue response into an [`Issue`].
pub fn parse_issue(stage: &'static str, body: &str) -> Result<Issue, GiteaError> {
    let value = decode(stage, body)?;
    value_to_issue(&value).ok_or_else(|| decode_err(stage, "issue missing number"))
}

/// Parse a pulls array into [`PullRequest`]s.
pub fn parse_pulls(stage: &'static str, body: &str) -> Result<Vec<PullRequest>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "pulls")?
        .iter()
        .filter_map(value_to_pull)
        .collect())
}

/// Parse a labels array into [`Label`]s.
pub fn parse_labels(stage: &'static str, body: &str) -> Result<Vec<Label>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "labels")?
        .iter()
        .filter_map(value_to_label)
        .collect())
}

/// Parse an issue-comments array into [`IssueComment`]s.
pub fn parse_comments(stage: &'static str, body: &str) -> Result<Vec<IssueComment>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "comments")?
        .iter()
        .filter_map(value_to_comment)
        .collect())
}

/// Parse a reviews array into [`Review`]s.
pub fn parse_reviews(stage: &'static str, body: &str) -> Result<Vec<Review>, GiteaError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "reviews")?
        .iter()
        .filter_map(value_to_review)
        .collect())
}

fn value_to_user(v: &Value) -> Option<User> {
    let login = v.get("login")?.as_str()?.to_string();
    Some(User { login })
}

fn value_to_label(v: &Value) -> Option<Label> {
    Some(Label {
        id: v.get("id")?.as_u64()?,
        name: v.get("name")?.as_str()?.to_string(),
    })
}

fn value_to_issue(v: &Value) -> Option<Issue> {
    let number = v.get("number")?.as_u64()?;
    let labels = v
        .get("labels")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_label).collect())
        .unwrap_or_default();
    let assignees = v
        .get("assignees")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_user).collect())
        .unwrap_or_default();
    Some(Issue {
        number,
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        state: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("open")
            .to_string(),
        labels,
        assignees,
    })
}

fn value_to_pull(v: &Value) -> Option<PullRequest> {
    let number = v.get("number")?.as_u64()?;
    let head_branch = v
        .get("head")
        .and_then(|h| h.get("ref"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let user = v.get("user").and_then(value_to_user).unwrap_or(User {
        login: String::new(),
    });
    Some(PullRequest {
        number,
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        head_branch,
        user,
    })
}

fn value_to_comment(v: &Value) -> Option<IssueComment> {
    let id = v.get("id")?.as_u64()?;
    let user = v.get("user").and_then(value_to_user).unwrap_or(User {
        login: String::new(),
    });
    let updated_at = v
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .unwrap_or(UNIX_EPOCH);
    Some(IssueComment {
        id,
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        user,
        updated_at,
    })
}

fn value_to_review(v: &Value) -> Option<Review> {
    let id = v.get("id")?.as_u64()?;
    let user = v.get("user").and_then(value_to_user).unwrap_or(User {
        login: String::new(),
    });
    let submitted_at = v
        .get("submitted_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .unwrap_or(UNIX_EPOCH);
    Some(Review {
        id,
        user,
        submitted_at,
    })
}

/// Parse an RFC-3339 / ISO-8601 timestamp into a [`SystemTime`], dependency-free
/// (the dep-free analogue of the Trello client's ObjectId-timestamp parsing).
///
/// Handles the forms Gitea emits: `2026-06-27T12:34:56Z`, a numeric offset
/// `…+02:00`/`…-05:00`, and fractional seconds `…12:34:56.789Z`. Returns `None`
/// for anything it cannot read, so a malformed timestamp degrades to a default
/// rather than panicking. Only times at or after the Unix epoch are represented.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    // Split date and time on the `T` (tolerate a space separator too).
    let (date, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d = date.splitn(3, '-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // The time runs up to the timezone designator (`Z`, `+`, or `-`). A bare time
    // with no designator is read as UTC.
    let (time, offset_secs) = split_offset(rest)?;
    let mut t = time.splitn(3, ':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_field = t.next().unwrap_or("0");
    // Drop any fractional part — second granularity is all the watermark needs.
    let second: i64 = sec_field.split('.').next()?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs;
    if total < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(total as u64))
}

/// Split a time string from its trailing timezone designator, returning the bare
/// `HH:MM:SS[.fff]` and the offset in seconds (positive east of UTC). A `Z` or an
/// absent designator is zero offset.
fn split_offset(time_and_tz: &str) -> Option<(&str, i64)> {
    if let Some(stripped) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        return Some((stripped, 0));
    }
    // Scan from the seconds onward for a `+`/`-` introducing the offset (the
    // date's hyphens are already consumed, so any `-` here is the tz sign).
    for (i, c) in time_and_tz.char_indices() {
        if (c == '+' || c == '-') && i > 0 {
            let (time, tz) = time_and_tz.split_at(i);
            let sign = if c == '+' { 1 } else { -1 };
            let body = &tz[1..];
            let (h, m) = body.split_once(':').unwrap_or((body, "0"));
            let h: i64 = h.parse().ok()?;
            let m: i64 = m.parse().ok()?;
            return Some((time, sign * (h * 3_600 + m * 60)));
        }
    }
    Some((time_and_tz, 0))
}

/// Days since 1970-01-01 for a civil `(year, month, day)` (Howard Hinnant's
/// `days_from_civil`, exact for the proleptic Gregorian calendar).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
pub use mock::{Action, MockClient};

#[cfg(test)]
mod mock {
    //! An in-memory [`GiteaClient`] (test-only). No network: every trigger and
    //! settings test drives this mock; the real [`Gitea`] HTTP code is exercised
    //! only against the loopback `Stub` below.

    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A recorded mutation against the mock forge, for assertions.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Action {
        /// An issue's assignees were replaced.
        Assign {
            /// The issue/PR number.
            index: u64,
            /// The new assignee set.
            assignees: Vec<String>,
        },
        /// A label was added to an issue.
        Label {
            /// The issue/PR number.
            index: u64,
            /// The label name added.
            name: String,
        },
        /// A label was removed from an issue (by id).
        Unlabel {
            /// The issue/PR number.
            index: u64,
            /// The label id removed (never the all-clearing bare path).
            id: String,
        },
        /// An issue's state was set.
        State {
            /// The issue/PR number.
            index: u64,
            /// The new state (`open`/`closed`).
            state: String,
        },
        /// A literal comment was posted on an issue/PR.
        Comment {
            /// The issue/PR number.
            index: u64,
            /// The comment body posted.
            body: String,
        },
    }

    /// An in-memory forge: tests seed issues/PRs/comments/reviews (each with an
    /// explicit timestamp), drive a trigger against it, and inspect the recorded
    /// [`Action`]s. A stage can be made to fail or panic, and a rival assignee can
    /// be injected on the next `patch_assignees` to exercise the lost-race path.
    #[derive(Default)]
    pub struct MockClient {
        me: Mutex<String>,
        repos: Mutex<HashMap<String, Vec<Repo>>>,
        issues: Mutex<Vec<Issue>>,
        pulls: Mutex<Vec<PullRequest>>,
        labels: Mutex<Vec<Label>>,
        comments: Mutex<HashMap<u64, Vec<IssueComment>>>,
        reviews: Mutex<HashMap<u64, Vec<Review>>>,
        actions: Mutex<Vec<Action>>,
        /// How many `list_issue_comments` calls were attempted — the seam a test
        /// reads to pin the default claim path's comment traffic at zero.
        comment_reads: Mutex<u32>,
        fail_stage: Mutex<Option<&'static str>>,
        panic_stage: Mutex<Option<&'static str>>,
        /// How many comments have been posted through `post_comment`, so each gets a
        /// distinct id and a strictly newer timestamp than any seeded one.
        posted: Mutex<u64>,
        /// When set, the next `patch_assignees` lands but is immediately overwritten
        /// by this rival login (the concurrent-claim race).
        rival_on_patch: Mutex<Option<String>>,
    }

    /// The id/timestamp base a `post_comment` mints from: far above the small ids and
    /// epoch-relative seconds tests seed, so a posted comment is always the newest.
    const POSTED_ID_BASE: u64 = 1_000_000;

    impl MockClient {
        /// A fresh forge whose authenticated user is `me`.
        pub fn new(me: &str) -> Self {
            let c = Self::default();
            *lock(&c.me) = me.to_string();
            c
        }

        /// Seed an org's repository list.
        pub(crate) fn set_org_repos(&self, org: &str, repos: &[Repo]) {
            lock(&self.repos).insert(org.to_string(), repos.to_vec());
        }

        /// Seed an issue (open, with the given labels and no assignees).
        pub fn add_issue(&self, number: u64, title: &str, body: &str, labels: &[&str]) {
            self.add_issue_assigned(number, title, body, labels, &[]);
        }

        /// Seed an open issue with the given labels **and** assignees. Unlike
        /// driving `patch_assignees`, this records no `Action`, so it seeds a
        /// starting state without polluting the recorded-mutation assertions.
        pub(crate) fn add_issue_assigned(
            &self,
            number: u64,
            title: &str,
            body: &str,
            labels: &[&str],
            assignees: &[&str],
        ) {
            let labels = labels.iter().map(|n| self.label(n)).collect::<Vec<_>>();
            let assignees = assignees
                .iter()
                .map(|l| User {
                    login: (*l).to_string(),
                })
                .collect();
            lock(&self.issues).push(Issue {
                number,
                title: title.to_string(),
                body: body.to_string(),
                state: "open".to_string(),
                labels,
                assignees,
            });
        }

        /// Seed an open PR authored by `author`, on head branch `head`. Gitea
        /// models a PR as an issue too, so a matching open issue entry is seeded so
        /// the assignee/label claim (which acts on the issue index) finds it.
        pub fn add_pull(&self, number: u64, author: &str, head: &str) {
            lock(&self.pulls).push(PullRequest {
                number,
                title: format!("PR {number}"),
                body: String::new(),
                head_branch: head.to_string(),
                user: User {
                    login: author.to_string(),
                },
            });
            lock(&self.issues).push(Issue {
                number,
                title: format!("PR {number}"),
                body: String::new(),
                state: "open".to_string(),
                labels: Vec::new(),
                assignees: Vec::new(),
            });
        }

        /// Seed a comment on an issue/PR by `author`, updated `secs` after epoch.
        pub fn add_comment(&self, index: u64, id: u64, author: &str, secs: u64) {
            self.add_comment_body(index, id, author, &format!("comment {id}"), secs);
        }

        /// Seed a comment with an explicit body — what the brief actually renders,
        /// so an attribution test can carry real prose rather than `comment <id>`.
        pub(crate) fn add_comment_body(
            &self,
            index: u64,
            id: u64,
            author: &str,
            body: &str,
            secs: u64,
        ) {
            lock(&self.comments)
                .entry(index)
                .or_default()
                .push(IssueComment {
                    id,
                    body: body.to_string(),
                    user: User {
                        login: author.to_string(),
                    },
                    updated_at: UNIX_EPOCH + Duration::from_secs(secs),
                });
        }

        /// Seed a review on a PR by `author`, submitted `secs` after epoch.
        pub fn add_review(&self, index: u64, id: u64, author: &str, secs: u64) {
            lock(&self.reviews).entry(index).or_default().push(Review {
                id,
                user: User {
                    login: author.to_string(),
                },
                submitted_at: UNIX_EPOCH + Duration::from_secs(secs),
            });
        }

        /// Make every call belonging to `stage` fail with a transport error.
        pub fn fail(&self, stage: &'static str) {
            *lock(&self.fail_stage) = Some(stage);
        }

        /// Stop failing.
        pub fn clear_failure(&self) {
            *lock(&self.fail_stage) = None;
        }

        /// Make every call belonging to `stage` panic (the slot-stranding vector).
        pub fn panic_on(&self, stage: &'static str) {
            *lock(&self.panic_stage) = Some(stage);
        }

        /// Arm a concurrent rival: the next `patch_assignees` is overwritten by
        /// `rival`, so the claim re-read loses the race.
        pub fn rival_claims_next(&self, rival: &str) {
            *lock(&self.rival_on_patch) = Some(rival.to_string());
        }

        /// The recorded mutations, in order.
        pub fn actions(&self) -> Vec<Action> {
            lock(&self.actions).clone()
        }

        /// How many comment reads the driver attempted (see `comment_reads`).
        pub(crate) fn comment_reads(&self) -> u32 {
            *lock(&self.comment_reads)
        }

        /// The current assignees on an issue/PR (for assertions).
        pub fn assignees_of(&self, index: u64) -> Vec<String> {
            lock(&self.issues)
                .iter()
                .find(|i| i.number == index)
                .map(|i| i.assignees.iter().map(|u| u.login.clone()).collect())
                .unwrap_or_default()
        }

        /// Whether issue/PR `index` carries label `name` (for assertions).
        pub fn has_label(&self, index: u64, name: &str) -> bool {
            lock(&self.issues)
                .iter()
                .find(|i| i.number == index)
                .map(|i| i.has_label(name))
                .unwrap_or(false)
        }

        /// Resolve (or lazily register) a label by name, minting a stable id.
        fn label(&self, name: &str) -> Label {
            let mut labels = lock(&self.labels);
            if let Some(l) = labels.iter().find(|l| l.name == name) {
                return l.clone();
            }
            let label = Label {
                id: labels.len() as u64 + 1,
                name: name.to_string(),
            };
            labels.push(label.clone());
            label
        }

        fn guard(&self, stage: &'static str) -> Result<(), GiteaError> {
            if *lock(&self.panic_stage) == Some(stage) {
                panic!("mock gitea panic at stage '{stage}'");
            }
            if *lock(&self.fail_stage) == Some(stage) {
                Err(GiteaError::Transport {
                    stage,
                    reason: "mock failure".into(),
                })
            } else {
                Ok(())
            }
        }
    }

    impl GiteaClient for MockClient {
        fn current_user(&self) -> Result<User, GiteaError> {
            self.guard("current user")?;
            Ok(User {
                login: lock(&self.me).clone(),
            })
        }

        fn org_repos(&self, org: &str) -> Result<Vec<Repo>, GiteaError> {
            self.guard("list org repos")?;
            Ok(lock(&self.repos).get(org).cloned().unwrap_or_default())
        }

        fn list_issues(
            &self,
            _repo: &Repo,
            state: &str,
            labels: &str,
        ) -> Result<Vec<Issue>, GiteaError> {
            self.guard("list issues")?;
            // Real Gitea's `labels=` filter is DEGENERATE when the named label is
            // not defined in the repo: it silently drops the filter and returns
            // *every* open issue (the over-claim bug the trigger must guard). Model
            // that here — only honour the label filter when the repo defines it.
            let defined = labels.is_empty() || lock(&self.labels).iter().any(|l| l.name == labels);
            Ok(lock(&self.issues)
                .iter()
                .filter(|i| state == "all" || i.state == state)
                .filter(|i| labels.is_empty() || !defined || i.has_label(labels))
                .cloned()
                .collect())
        }

        fn list_open_pulls(&self, _repo: &Repo) -> Result<Vec<PullRequest>, GiteaError> {
            self.guard("list pulls")?;
            Ok(lock(&self.pulls).clone())
        }

        fn get_issue(&self, _repo: &Repo, index: u64) -> Result<Issue, GiteaError> {
            self.guard("get issue")?;
            lock(&self.issues)
                .iter()
                .find(|i| i.number == index)
                .cloned()
                .ok_or(GiteaError::Status {
                    stage: "get issue",
                    status: 404,
                })
        }

        fn patch_assignees(
            &self,
            _repo: &Repo,
            index: u64,
            assignees: &[String],
        ) -> Result<Issue, GiteaError> {
            self.guard("patch assignees")?;
            let rival = lock(&self.rival_on_patch).take();
            let mut issues = lock(&self.issues);
            let issue =
                issues
                    .iter_mut()
                    .find(|i| i.number == index)
                    .ok_or(GiteaError::Status {
                        stage: "patch assignees",
                        status: 404,
                    })?;
            // The write lands, then (if armed) a concurrent rival overwrites it —
            // the lost-race the claim re-read must detect.
            issue.assignees = assignees
                .iter()
                .map(|l| User { login: l.clone() })
                .collect();
            if let Some(rival) = rival {
                issue.assignees = vec![User { login: rival }];
            }
            lock(&self.actions).push(Action::Assign {
                index,
                assignees: assignees.to_vec(),
            });
            Ok(issue.clone())
        }

        fn set_state(&self, _repo: &Repo, index: u64, state: &str) -> Result<(), GiteaError> {
            self.guard("set state")?;
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                issue.state = state.to_string();
            }
            lock(&self.actions).push(Action::State {
                index,
                state: state.to_string(),
            });
            Ok(())
        }

        fn label_id(&self, _repo: &Repo, name: &str) -> Result<Option<String>, GiteaError> {
            self.guard("list labels")?;
            Ok(lock(&self.labels)
                .iter()
                .find(|l| l.name == name)
                .map(|l| l.id.to_string()))
        }

        fn add_label(&self, _repo: &Repo, index: u64, name: &str) -> Result<(), GiteaError> {
            self.guard("add label")?;
            let label = self.label(name);
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                if !issue.has_label(name) {
                    issue.labels.push(label);
                }
            }
            lock(&self.actions).push(Action::Label {
                index,
                name: name.to_string(),
            });
            Ok(())
        }

        fn remove_label(&self, _repo: &Repo, index: u64, id: &str) -> Result<(), GiteaError> {
            self.guard("remove label")?;
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                issue.labels.retain(|l| l.id.to_string() != id);
            }
            lock(&self.actions).push(Action::Unlabel {
                index,
                id: id.to_string(),
            });
            Ok(())
        }

        fn list_issue_comments(
            &self,
            _repo: &Repo,
            index: u64,
        ) -> Result<Vec<IssueComment>, GiteaError> {
            // Counted before the guard: an attempted read is traffic even when the
            // stage is failed.
            *lock(&self.comment_reads) += 1;
            self.guard("list comments")?;
            Ok(lock(&self.comments)
                .get(&index)
                .cloned()
                .unwrap_or_default())
        }

        fn post_comment(&self, _repo: &Repo, index: u64, text: &str) -> Result<(), GiteaError> {
            self.guard("post comment")?;
            // A posted comment joins the thread, authored by the authenticated user
            // and newest — as the forge does. A later read must see it, or the
            // last-speaker logic could never observe afkd's own word.
            let me = lock(&self.me).clone();
            let n = {
                let mut posted = lock(&self.posted);
                *posted += 1;
                *posted
            };
            lock(&self.comments)
                .entry(index)
                .or_default()
                .push(IssueComment {
                    id: POSTED_ID_BASE + n,
                    body: text.to_string(),
                    user: User { login: me },
                    updated_at: UNIX_EPOCH + Duration::from_secs(POSTED_ID_BASE + n),
                });
            lock(&self.actions).push(Action::Comment {
                index,
                body: text.to_string(),
            });
            Ok(())
        }

        fn list_pull_reviews(&self, _repo: &Repo, index: u64) -> Result<Vec<Review>, GiteaError> {
            self.guard("list reviews")?;
            Ok(lock(&self.reviews).get(&index).cloned().unwrap_or_default())
        }
    }

    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn repo() -> Repo {
        Repo {
            owner: "o".into(),
            name: "r".into(),
        }
    }

    #[test]
    fn claim_patch_then_reread_reflects_the_assignee() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        let issue = c.patch_assignees(&repo(), 7, &["me".into()]).unwrap();
        assert_eq!(issue.assignees, vec![User { login: "me".into() }]);
        assert_eq!(c.assignees_of(7), vec!["me".to_string()]);
    }

    #[test]
    fn rival_injection_overwrites_our_patch() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.rival_claims_next("rival");
        let issue = c.patch_assignees(&repo(), 7, &["me".into()]).unwrap();
        assert_eq!(
            issue.assignees,
            vec![User {
                login: "rival".into()
            }]
        );
    }

    #[test]
    fn label_add_then_remove_by_id() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        c.add_label(&repo(), 7, "afkd/claimed").unwrap();
        assert!(c.has_label(7, "afkd/claimed"));
        let id = c.label_id(&repo(), "afkd/claimed").unwrap().unwrap();
        c.remove_label(&repo(), 7, &id).unwrap();
        assert!(!c.has_label(7, "afkd/claimed"));
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Unlabel { id: got, .. } if got == &id)));
    }

    #[test]
    fn failure_injection_is_scoped_to_a_stage() {
        let c = MockClient::new("me");
        c.fail("list issues");
        assert!(c.list_issues(&repo(), "open", "").is_err());
        c.clear_failure();
        assert!(c.list_issues(&repo(), "open", "").is_ok());
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn parse_rfc3339_handles_z_offset_and_fractional() {
        // 2021-01-01T00:00:00Z = 1609459200.
        let z = parse_rfc3339("2021-01-01T00:00:00Z").unwrap();
        assert_eq!(z, UNIX_EPOCH + Duration::from_secs(1_609_459_200));
        // The same instant expressed with a +02:00 offset reads two hours earlier
        // in UTC terms (02:00+02:00 == 00:00Z).
        let off = parse_rfc3339("2021-01-01T02:00:00+02:00").unwrap();
        assert_eq!(off, z);
        // A negative offset.
        let neg = parse_rfc3339("2020-12-31T19:00:00-05:00").unwrap();
        assert_eq!(neg, z);
        // Fractional seconds are accepted (and truncated to the second).
        let frac = parse_rfc3339("2021-01-01T00:00:00.123456Z").unwrap();
        assert_eq!(frac, z);
        // Garbage is rejected.
        assert!(parse_rfc3339("not a date").is_none());
        assert!(parse_rfc3339("2021-13-01T00:00:00Z").is_none());
    }

    #[test]
    fn parse_rfc3339_rejects_out_of_range_and_pre_epoch_times() {
        // An out-of-range clock field (hour 24) is refused.
        assert!(parse_rfc3339("2021-01-01T24:00:00Z").is_none());
        assert!(parse_rfc3339("2021-01-01T00:60:00Z").is_none());
        // A civil time before the Unix epoch has no representation here.
        assert!(parse_rfc3339("1969-12-31T23:00:00Z").is_none());
        // A positive offset that pushes a near-epoch time below zero is refused.
        assert!(parse_rfc3339("1970-01-01T00:00:00+01:00").is_none());
    }

    #[test]
    fn parse_rfc3339_reads_a_bare_time_with_no_designator_as_utc() {
        // No `Z`/`+`/`-` designator ⇒ zero offset (read as UTC), the
        // `split_offset` fall-through arm.
        let bare = parse_rfc3339("2021-01-01T00:00:00").unwrap();
        assert_eq!(bare, UNIX_EPOCH + Duration::from_secs(1_609_459_200));
    }

    #[test]
    fn parse_issues_reads_number_state_labels_and_assignees() {
        let body = r#"[
            {"number":4,"title":"Fix","body":"do it","state":"open",
             "labels":[{"id":9,"name":"afkd/ready"}],
             "assignees":[{"login":"bot"}]}
        ]"#;
        let issues = parse_issues("list issues", body).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 4);
        assert_eq!(issues[0].title, "Fix");
        assert!(issues[0].has_label("afkd/ready"));
        assert_eq!(issues[0].assignees[0].login, "bot");
    }

    #[test]
    fn parse_pulls_reads_head_branch_and_author() {
        let body = r#"[{"number":12,"title":"PR","body":"","head":{"ref":"feature/x"},
                        "user":{"login":"bot"}}]"#;
        let pulls = parse_pulls("list pulls", body).unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].number, 12);
        assert_eq!(pulls[0].head_branch, "feature/x");
        assert_eq!(pulls[0].user.login, "bot");
    }

    #[test]
    fn parse_repos_reads_full_name_pairs() {
        let body = r#"[{"full_name":"acme/widgets"},{"full_name":"acme/gadgets"}]"#;
        let repos = parse_repos("list org repos", body).unwrap();
        assert_eq!(
            repos,
            vec![
                Repo {
                    owner: "acme".into(),
                    name: "widgets".into()
                },
                Repo {
                    owner: "acme".into(),
                    name: "gadgets".into()
                },
            ]
        );
    }

    #[test]
    fn parse_comments_and_reviews_read_authors_and_times() {
        let comments = parse_comments(
            "list comments",
            r#"[{"id":1,"body":"hi","user":{"login":"human"},"updated_at":"2021-01-01T00:00:00Z"}]"#,
        )
        .unwrap();
        assert_eq!(comments[0].user.login, "human");
        assert_eq!(
            comments[0].updated_at,
            UNIX_EPOCH + Duration::from_secs(1_609_459_200)
        );
        let reviews = parse_reviews(
            "list reviews",
            r#"[{"id":2,"user":{"login":"human"},"submitted_at":"2021-01-01T00:00:00Z"}]"#,
        )
        .unwrap();
        assert_eq!(reviews[0].user.login, "human");
    }

    #[test]
    fn decode_failures_are_tagged_with_their_stage() {
        let err = parse_issues("list issues", "not json").unwrap_err();
        assert_eq!(err.stage(), "list issues");
        let err = parse_repos("list org repos", r#"{"not":"array"}"#).unwrap_err();
        assert!(matches!(err, GiteaError::Decode { .. }));
    }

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
    }

    #[test]
    fn gitea_error_stage_is_reported_for_every_variant() {
        assert_eq!(
            GiteaError::Status {
                stage: "list issues",
                status: 500
            }
            .stage(),
            "list issues"
        );
        assert_eq!(
            GiteaError::Transport {
                stage: "get issue",
                reason: "x".into()
            }
            .stage(),
            "get issue"
        );
        assert_eq!(
            GiteaError::Decode {
                stage: "set state",
                reason: "y".into()
            }
            .stage(),
            "set state"
        );
    }
}

#[cfg(test)]
mod http_tests {
    //! The real [`Gitea`] HTTP client's request construction, exercised against a
    //! loopback `Stub` (a local socket — **no external network**, the posture
    //! ADR-0031 endorses). Each test pins one endpoint's method + path so every
    //! cited path has a test in the one place the paths live.

    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    /// What the stub saw on the wire: method, target (path?query), headers, body.
    struct Captured {
        method: String,
        target: String,
        headers: Vec<String>,
        body: String,
    }

    impl Captured {
        fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or("")
        }
        fn has_query(&self, key: &str, value: &str) -> bool {
            let q = match self.target.split_once('?') {
                Some((_, q)) => q,
                None => return false,
            };
            q.split('&').any(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                k == key && url_decode(v) == value
            })
        }
        fn header(&self, name: &str) -> Option<String> {
            // Match the header name case-insensitively, but return the value with
            // its original case preserved (the token's case matters).
            let want = format!("{}:", name.to_ascii_lowercase());
            self.headers.iter().find_map(|h| {
                if h.to_ascii_lowercase().starts_with(&want) {
                    Some(h[want.len()..].trim().to_string())
                } else {
                    None
                }
            })
        }
    }

    fn url_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'%' if i + 2 < bytes.len() => {
                    let hi = (bytes[i + 1] as char).to_digit(16);
                    let lo = (bytes[i + 2] as char).to_digit(16);
                    if let (Some(hi), Some(lo)) = (hi, lo) {
                        out.push((hi * 16 + lo) as u8);
                        i += 3;
                        continue;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A one-shot HTTP/1.1 stub: serves one canned reply to one request and hands
    /// the captured request back, driving the real [`Gitea`] code over a socket.
    struct Stub {
        base: String,
        handle: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<Captured>,
    }

    impl Stub {
        fn serve(response: impl Into<String>) -> Self {
            let response = response.into();
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut start = String::new();
                reader.read_line(&mut start).expect("read start line");
                let mut parts = start.trim_end().split(' ');
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut headers = Vec::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read header");
                    let trimmed = line.trim_end().to_string();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = rest.trim().parse().unwrap_or(0);
                    }
                    headers.push(trimmed);
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    reader.read_exact(&mut body).expect("read body");
                }
                stream.write_all(response.as_bytes()).expect("write reply");
                stream.flush().ok();
                tx.send(Captured {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                })
                .ok();
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                handle: Some(handle),
                rx,
            }
        }

        fn client(&self, token: &str) -> Gitea {
            Gitea::new(&self.base, token)
        }

        fn captured(self) -> Captured {
            let captured = self.rx.recv().expect("stub captured a request");
            if let Some(h) = self.handle {
                let _ = h.join();
            }
            captured
        }
    }

    fn ok_json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    #[test]
    fn current_user_gets_user_with_token_auth() {
        let stub = Stub::serve(ok_json(r#"{"login":"bot"}"#));
        let client = stub.client("SECRET");
        let user = client.current_user().unwrap();
        assert_eq!(user.login, "bot");
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/user");
        assert_eq!(req.header("authorization").as_deref(), Some("token SECRET"));
    }

    #[test]
    fn a_padded_or_trailing_slash_base_url_still_requests_one_slash() {
        // A sub-path instance (`https://example.com/gitea/`) shows the doubling
        // unambiguously in the captured target: untrimmed, the request line reads
        // `/gitea//api/v1/user`.
        let stub = Stub::serve(ok_json(r#"{"login":"bot"}"#));
        Gitea::new(format!("{}/gitea/", stub.base), "t")
            .current_user()
            .unwrap();
        assert_eq!(stub.captured().path(), "/gitea/api/v1/user");
        // A bare host is not spared — nothing collapses the empty first segment, so
        // untrimmed this sends `GET //api/v1/user`.
        let stub = Stub::serve(ok_json(r#"{"login":"bot"}"#));
        Gitea::new(format!("{}/", stub.base), "t")
            .current_user()
            .unwrap();
        assert_eq!(stub.captured().path(), "/api/v1/user");
        // Whitespace around a pasted base is not a path problem but a parse one: the
        // padded string is not a URL (here, `127.0.0.1:PORT  ` is an invalid port),
        // so untrimmed this never reaches the socket at all.
        let stub = Stub::serve(ok_json(r#"{"login":"bot"}"#));
        Gitea::new(format!("  {}  ", stub.base), "t")
            .current_user()
            .unwrap();
        assert_eq!(stub.captured().path(), "/api/v1/user");
    }

    #[test]
    fn list_issues_sends_type_state_and_labels() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_issues(&repo(), "open", "afkd/ready").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues");
        assert!(req.has_query("type", "issues"));
        assert!(req.has_query("state", "open"));
        assert!(req.has_query("labels", "afkd/ready"));
    }

    #[test]
    fn list_open_pulls_sends_state_open() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_open_pulls(&repo()).unwrap();
        let req = stub.captured();
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/pulls");
        assert!(req.has_query("state", "open"));
    }

    #[test]
    fn get_issue_reads_the_index_path() {
        let stub = Stub::serve(ok_json(r#"{"number":5,"title":"T","state":"open"}"#));
        let client = stub.client("t");
        let issue = client.get_issue(&repo(), 5).unwrap();
        assert_eq!(issue.number, 5);
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5");
    }

    #[test]
    fn patch_assignees_patches_the_assignee_body() {
        let stub = Stub::serve(ok_json(
            r#"{"number":5,"title":"T","state":"open","assignees":[{"login":"bot"}]}"#,
        ));
        let client = stub.client("t");
        client
            .patch_assignees(&repo(), 5, &["bot".to_string()])
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PATCH");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5");
        assert!(req.body.contains("assignees"));
        assert!(req.body.contains("bot"));
    }

    #[test]
    fn set_state_patches_the_state_body() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client.set_state(&repo(), 5, "closed").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PATCH");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5");
        assert!(req.body.contains("closed"));
    }

    #[test]
    fn label_id_lists_labels_and_resolves_the_name() {
        let stub = Stub::serve(ok_json(r#"[{"id":3,"name":"afkd/claimed"}]"#));
        let client = stub.client("t");
        let id = client.label_id(&repo(), "afkd/claimed").unwrap();
        assert_eq!(id.as_deref(), Some("3"));
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/labels");
    }

    #[test]
    fn add_label_posts_the_labels_body() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.add_label(&repo(), 5, "afkd/claimed").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5/labels");
        assert!(req.body.contains("afkd/claimed"));
    }

    #[test]
    fn remove_label_deletes_the_id_path() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client.remove_label(&repo(), 5, "3").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "DELETE");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5/labels/3");
    }

    #[test]
    fn list_issue_comments_reads_the_comments_path() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_issue_comments(&repo(), 5).unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5/comments");
    }

    #[test]
    fn post_comment_posts_the_body() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client.post_comment(&repo(), 5, "handled by afkd").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/issues/5/comments");
        assert!(req.body.contains("handled by afkd"));
    }

    #[test]
    fn list_pull_reviews_reads_the_reviews_path() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_pull_reviews(&repo(), 5).unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v1/repos/acme/widgets/pulls/5/reviews");
    }

    #[test]
    fn org_repos_reads_the_orgs_path() {
        let stub = Stub::serve(ok_json(r#"[{"full_name":"acme/widgets"}]"#));
        let client = stub.client("t");
        let repos = client.org_repos("acme").unwrap();
        assert_eq!(repos.len(), 1);
        let req = stub.captured();
        assert_eq!(req.path(), "/api/v1/orgs/acme/repos");
    }

    #[test]
    fn non_success_status_maps_to_status_error_tagged_with_stage() {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let stub = Stub::serve(resp);
        let client = stub.client("t");
        let err = client.get_issue(&repo(), 9).unwrap_err();
        assert!(matches!(
            err,
            GiteaError::Status {
                stage: "get issue",
                status: 404
            }
        ));
        let _ = stub.captured();
    }

    /// A reply that promises more body bytes (`Content-Length`) than it sends, then closes
    /// the socket: reading it to a string hits a premature EOF. Drives the `body` decode
    /// arm the ordinary `ok_json` shape (an exact length) never reaches.
    fn truncated_body() -> String {
        // Declare 64 body bytes but send only one, then the stub thread drops the stream
        // (EOF). `into_string()` reads to the promised length, sees the socket close early,
        // and returns an `io::Error` — mapped to `GiteaError::Decode`.
        "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nContent-Type: application/json\r\n\r\n{"
            .to_string()
    }

    /// A bare `500` with no body — a forge fault mid-request, distinct from the `404`
    /// eligibility miss above. Drives the `?`-propagation early-return of the three
    /// GET-then-parse methods (`label_id`/`list_issue_comments`/`list_pull_reviews`).
    fn server_error() -> &'static str {
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n"
    }

    #[test]
    fn a_truncated_body_maps_to_a_decode_error() {
        // `body` reads the response text BEFORE any parse, so the premature EOF surfaces as
        // `Decode` tagged with the request's stage — not a `Status`/`Transport`.
        let stub = Stub::serve(truncated_body());
        let client = stub.client("t");
        let err = client.current_user().unwrap_err();
        assert!(
            matches!(
                err,
                GiteaError::Decode {
                    stage: "current user",
                    ..
                }
            ),
            "a truncated body must map to a staged Decode error, got {err:?}"
        );
        let _ = stub.captured();
    }

    #[test]
    fn label_id_propagates_a_forge_error() {
        let stub = Stub::serve(server_error());
        let client = stub.client("t");
        let err = client.label_id(&repo(), "afkd/claimed").unwrap_err();
        assert!(
            matches!(
                err,
                GiteaError::Status {
                    stage: "list labels",
                    status: 500
                }
            ),
            "a 500 on the labels GET must propagate out of label_id, got {err:?}"
        );
        let _ = stub.captured();
    }

    #[test]
    fn list_issue_comments_propagates_a_forge_error() {
        let stub = Stub::serve(server_error());
        let client = stub.client("t");
        let err = client.list_issue_comments(&repo(), 5).unwrap_err();
        assert!(
            matches!(
                err,
                GiteaError::Status {
                    stage: "list comments",
                    status: 500
                }
            ),
            "a 500 on the comments GET must propagate out of list_issue_comments, got {err:?}"
        );
        let _ = stub.captured();
    }

    #[test]
    fn list_pull_reviews_propagates_a_forge_error() {
        let stub = Stub::serve(server_error());
        let client = stub.client("t");
        let err = client.list_pull_reviews(&repo(), 5).unwrap_err();
        assert!(
            matches!(
                err,
                GiteaError::Status {
                    stage: "list reviews",
                    status: 500
                }
            ),
            "a 500 on the reviews GET must propagate out of list_pull_reviews, got {err:?}"
        );
        let _ = stub.captured();
    }

    #[test]
    fn transport_error_reason_never_carries_the_token() {
        // A transport failure must not fold the token into the logged error. Point
        // a client (with a recognizable token) at a dead port and assert the secret
        // appears nowhere in the resulting error, Display included.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let token = "SUPERSECRET-PAT-9f3a";
        let client = Gitea::new(format!("http://127.0.0.1:{port}"), token);
        let err = client.current_user().unwrap_err();
        let GiteaError::Transport { reason, .. } = &err else {
            panic!("expected a transport error, got {err:?}");
        };
        assert!(
            !reason.contains(token),
            "token leaked into reason: {reason}"
        );
        assert!(
            !err.to_string().contains(token),
            "token leaked into Display: {err}"
        );
    }
}
