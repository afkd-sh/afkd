//! The mockable GitHub client seam both triggers drive, the plain value types it
//! exchanges, the typed [`GithubError`], the **real [`Github`] HTTP client** over
//! the REST v3 surface, and a `#[cfg(test)]` in-memory `MockClient` for offline
//! tests.
//!
//! All GitHub-specific knowledge lives here — every endpoint path, every request
//! payload, the `Authorization: Bearer <token>` auth, the cloud-vs-GHES host
//! resolution, and the RFC-3339 + JSON parsing — so the version-drift blast radius
//! is **one file** (ADR-0041). Each endpoint carries a citing comment to
//! docs.github.com so a drift fix is a one-place edit.
//!
//! The seam ([`GithubClient`]) carries only what the triggers need, **by meaning**
//! (resolve the current user, list issues/PRs, claim by assignee/label, read
//! comments/reviews) — the REST shape stays confined to the [`Github`] adapter.
//! The blocking [`ureq`] client matches afkd's threads/sync runtime (no async); the
//! response *parsing* is split into pure functions ([`parse_issues`] and friends,
//! [`parse_rfc3339`]) that are unit-tested with no network. The HTTP layer itself
//! is exercised only against a loopback `Stub` (no external host).
//!
//! GitHub diverges from the Gitea template in four documented places: the host
//! resolution ([`github_api_base`]), the `Bearer` auth header, the dedicated
//! assignee add/remove endpoints, and label removal by name (never the all-clearing
//! bare `…/labels` path). A pull request is an issue for label/assignee/comment
//! purposes, exactly as on Gitea.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use thiserror::Error;

/// A repository coordinate: the `(owner, name)` pair parsed once from the
/// `repo "owner/name"` setting.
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

    /// The `"owner/name"` rendering (the `GITHUB_REPO` env value the run carries).
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A GitHub user, identified by login. The token's own login (from
/// [`GithubClient::current_user`]) is the claim identity and the `author_me` filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The user's login handle.
    pub login: String,
}

/// An issue: the unit of work the issue trigger turns into a run. GitHub models a
/// PR as an issue too, so the claim fields (`assignees`/`labels`) apply to both.
/// Labels are held by **name** — removal is by name, so no numeric id is needed.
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

/// A failure reaching GitHub, tagged with the stage it struck so a swallowed poll
/// error logs *where* it happened (mirroring Gitea's `GiteaError`).
#[derive(Debug, Error)]
pub enum GithubError {
    /// The forge answered with a non-success HTTP status.
    #[error("github {stage}: forge returned status {status}")]
    Status {
        /// The stage of work the call belonged to (e.g. `list issues`).
        stage: &'static str,
        /// The HTTP status code returned.
        status: u16,
    },
    /// The request never produced a response (connection/transport failure).
    #[error("github {stage}: no response ({reason})")]
    Transport {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable transport reason (built URL-free, so no token leaks).
        reason: String,
    },
    /// The response body could not be decoded into the expected shape.
    #[error("github {stage}: undecodable response ({reason})")]
    Decode {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable decode reason.
        reason: String,
    },
}

impl GithubError {
    /// The stage label this error was tagged with (for swallowed-poll logging).
    pub fn stage(&self) -> &'static str {
        match self {
            GithubError::Status { stage, .. }
            | GithubError::Transport { stage, .. }
            | GithubError::Decode { stage, .. } => stage,
        }
    }
}

/// The GitHub operations the triggers need, by meaning (not by REST shape).
///
/// `Send + Sync` because each trigger shares one client across its poll loop and
/// the background unit threads it launches.
pub trait GithubClient: Send + Sync {
    /// Resolve the authenticated user (the token's own login) — `GET /user`.
    fn current_user(&self) -> Result<User, GithubError>;

    /// List issues in `repo` filtered by `state` and (comma-separated) `labels` —
    /// `GET /repos/{o}/{r}/issues?state&labels`. Issues only: the pull requests
    /// GitHub folds into that endpoint are not returned.
    fn list_issues(
        &self,
        repo: &Repo,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GithubError>;

    /// List the open pull requests of `repo` —
    /// `GET /repos/{o}/{r}/pulls?state=open`.
    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GithubError>;

    /// Read one issue (the claim re-read) — `GET /repos/{o}/{r}/issues/{number}`.
    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GithubError>;

    /// Add assignees to an issue (additive) —
    /// `POST /repos/{o}/{r}/issues/{number}/assignees`.
    fn add_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError>;

    /// Remove assignees from an issue —
    /// `DELETE /repos/{o}/{r}/issues/{number}/assignees`.
    fn remove_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError>;

    /// Set an issue's state (`open`/`closed`) —
    /// `PATCH /repos/{o}/{r}/issues/{number}`.
    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GithubError>;

    /// Add a label (by name) to an issue —
    /// `POST /repos/{o}/{r}/issues/{number}/labels`.
    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError>;

    /// Remove one label (by name) from an issue —
    /// `DELETE /repos/{o}/{r}/issues/{number}/labels/{name}`.
    fn remove_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError>;

    /// List an issue/PR's top-level comments —
    /// `GET /repos/{o}/{r}/issues/{number}/comments`.
    fn list_issue_comments(
        &self,
        repo: &Repo,
        index: u64,
    ) -> Result<Vec<IssueComment>, GithubError>;

    /// Post a literal comment on an issue/PR —
    /// `POST /repos/{o}/{r}/issues/{number}/comments`.
    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GithubError>;

    /// List a PR's reviews — `GET /repos/{o}/{r}/pulls/{number}/reviews`.
    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GithubError>;
}

/// Sharing a client behind an [`Arc`](std::sync::Arc) keeps it a [`GithubClient`],
/// so a caller can retain a handle while also handing a trigger a boxed client.
impl<T: GithubClient> GithubClient for std::sync::Arc<T> {
    fn current_user(&self) -> Result<User, GithubError> {
        (**self).current_user()
    }
    fn list_issues(
        &self,
        repo: &Repo,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GithubError> {
        (**self).list_issues(repo, state, labels)
    }
    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GithubError> {
        (**self).list_open_pulls(repo)
    }
    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GithubError> {
        (**self).get_issue(repo, index)
    }
    fn add_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError> {
        (**self).add_assignees(repo, index, assignees)
    }
    fn remove_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError> {
        (**self).remove_assignees(repo, index, assignees)
    }
    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GithubError> {
        (**self).set_state(repo, index, state)
    }
    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
        (**self).add_label(repo, index, name)
    }
    fn remove_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
        (**self).remove_label(repo, index, name)
    }
    fn list_issue_comments(
        &self,
        repo: &Repo,
        index: u64,
    ) -> Result<Vec<IssueComment>, GithubError> {
        (**self).list_issue_comments(repo, index)
    }
    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GithubError> {
        (**self).post_comment(repo, index, text)
    }
    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GithubError> {
        (**self).list_pull_reviews(repo, index)
    }
}

/// Resolve a configured `host` to the REST API root every endpoint hangs off.
///
/// Cloud — empty, `github.com`, or `http(s)://github.com` — is
/// `https://api.github.com` (paths hang directly off it: `/repos/…`). Any other
/// host is treated as GitHub Enterprise Server, whose API lives under `/api/v3`
/// of the host: the scheme is preserved when present, else `https://` is
/// prepended, and a trailing slash is trimmed.
pub fn github_api_base(host: &str) -> String {
    let host = host.trim();
    // Compare scheme-insensitively against the cloud hostname.
    let bare = host
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    if host.is_empty() || bare == "github.com" {
        return "https://api.github.com".to_string();
    }
    let with_scheme = if host.starts_with("http://") || host.starts_with("https://") {
        host.trim_end_matches('/').to_string()
    } else {
        format!("https://{bare}")
    };
    format!("{with_scheme}/api/v3")
}

/// Percent-encode a string for use as a single URL path segment (the label name in
/// the by-name removal path), escaping every byte outside the unreserved set.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// How long a forge call waits to establish a connection before giving up. A
/// wedged socket must not park a unit thread forever (it would never reach the
/// in-flight slot release), so even the "healthy" budget is finite.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a forge call waits for the response (read/write) before giving up.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A [`GithubClient`] backed by the GitHub REST API.
pub struct Github {
    /// The resolved API root (cloud `https://api.github.com`, or GHES `…/api/v3`).
    base: String,
    token: String,
    /// A timeout-configured agent: every call rides finite connect/read/write
    /// budgets so a wedged forge request becomes an error rather than a hang.
    agent: ureq::Agent,
}

impl Github {
    /// A client for `host` (empty/`github.com` → the cloud API, any other host a
    /// GHES base) authenticating with `token` as `Authorization: Bearer <token>`.
    pub fn new(host: impl AsRef<str>, token: impl Into<String>) -> Self {
        Self::with_base(github_api_base(host.as_ref()), token)
    }

    /// A client against an already-resolved API `base` (the loopback `Stub` uses
    /// this to bypass host resolution and point at a local socket).
    pub fn with_base(base: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_timeouts(base, token, DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT)
    }

    /// As [`with_base`](Self::with_base) but with explicit connect/read timeouts.
    /// The `read` budget bounds the write side too.
    pub fn with_timeouts(
        base: impl Into<String>,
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
            base: base.into(),
            token: token.into(),
            agent,
        }
    }

    /// The absolute URL for an API-root-relative `path`.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// GET `path` with Bearer auth, returning the body text.
    fn get(&self, stage: &'static str, path: &str) -> Result<String, GithubError> {
        let req = self
            .agent
            .get(&self.url(path))
            .set("Authorization", &self.auth_header());
        body(stage, req.call())
    }

    /// The `Authorization: Bearer <token>` header value. Auth rides a header (never
    /// a URL query), so the token cannot leak through a transport-error URL.
    fn auth_header(&self) -> String {
        format!("Bearer {}", self.token)
    }
}

/// Send a JSON `payload` as the request body with the right content type, mapping
/// the outcome onto a [`GithubError`] and reading the body text. We serialize via
/// `serde_json` and `send_string` rather than ureq's `send_json` (which needs
/// ureq's `json` feature), keeping the dep set minimal.
fn send_json(
    stage: &'static str,
    req: ureq::Request,
    payload: &Value,
) -> Result<String, GithubError> {
    let result = req
        .set("Content-Type", "application/json")
        .send_string(&payload.to_string());
    body(stage, result)
}

/// Execute a built request, mapping ureq's outcome onto a [`GithubError`] and
/// reading the body text.
fn body(
    stage: &'static str,
    result: Result<ureq::Response, ureq::Error>,
) -> Result<String, GithubError> {
    match result {
        Ok(resp) => resp.into_string().map_err(|e| GithubError::Decode {
            stage,
            reason: e.to_string(),
        }),
        Err(ureq::Error::Status(status, _)) => Err(GithubError::Status { stage, status }),
        Err(ureq::Error::Transport(t)) => Err(GithubError::Transport {
            stage,
            reason: transport_reason(&t),
        }),
    }
}

/// A transport failure's reason, built **without** the request URL — so even
/// though auth rides a header (not the URL), the diagnostic stays URL-free.
fn transport_reason(t: &ureq::Transport) -> String {
    match t.message() {
        Some(message) => format!("{}: {message}", t.kind()),
        None => t.kind().to_string(),
    }
}

impl GithubClient for Github {
    fn current_user(&self) -> Result<User, GithubError> {
        let stage = "current user";
        // GET /user → the authenticated user.
        let body = self.get(stage, "/user")?;
        parse_user(stage, &body)
    }

    fn list_issues(
        &self,
        repo: &Repo,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GithubError> {
        let stage = "list issues";
        // GET /repos/{o}/{r}/issues?state=&labels= → issues carrying the source
        // label. GitHub folds PRs into the issues list and the API offers no
        // server-side filter for that, so [`parse_issues`] drops the PR entries —
        // PRs belong to the PR-review trigger, not this one.
        let req = self
            .agent
            .get(&self.url(&format!("/repos/{}/{}/issues", repo.owner, repo.name)))
            .set("Authorization", &self.auth_header())
            .query("state", state)
            .query("labels", labels);
        let body = body(stage, req.call())?;
        parse_issues(stage, &body)
    }

    fn list_open_pulls(&self, repo: &Repo) -> Result<Vec<PullRequest>, GithubError> {
        let stage = "list pulls";
        // GET /repos/{o}/{r}/pulls?state=open → the repo's open PRs.
        let req = self
            .agent
            .get(&self.url(&format!("/repos/{}/{}/pulls", repo.owner, repo.name)))
            .set("Authorization", &self.auth_header())
            .query("state", "open");
        let body = body(stage, req.call())?;
        parse_pulls(stage, &body)
    }

    fn get_issue(&self, repo: &Repo, index: u64) -> Result<Issue, GithubError> {
        let stage = "get issue";
        // GET /repos/{o}/{r}/issues/{number} → one issue (the claim re-read).
        let body = self.get(
            stage,
            &format!("/repos/{}/{}/issues/{index}", repo.owner, repo.name),
        )?;
        parse_issue(stage, &body)
    }

    fn add_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError> {
        let stage = "add assignees";
        // POST /repos/{o}/{r}/issues/{number}/assignees { assignees } → add the
        // named users (additive; the dedicated endpoint, not the issue PATCH).
        let req = self
            .agent
            .post(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/assignees",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "assignees": assignees })).map(|_| ())
    }

    fn remove_assignees(
        &self,
        repo: &Repo,
        index: u64,
        assignees: &[String],
    ) -> Result<(), GithubError> {
        let stage = "remove assignees";
        // DELETE /repos/{o}/{r}/issues/{number}/assignees { assignees } → remove the
        // named users (removes only the bot on `unassign`, never an all-clear).
        let req = self
            .agent
            .request(
                "DELETE",
                &self.url(&format!(
                    "/repos/{}/{}/issues/{index}/assignees",
                    repo.owner, repo.name
                )),
            )
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "assignees": assignees })).map(|_| ())
    }

    fn set_state(&self, repo: &Repo, index: u64, state: &str) -> Result<(), GithubError> {
        let stage = "set state";
        // PATCH /repos/{o}/{r}/issues/{number} { state } → open→closed.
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

    fn add_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
        let stage = "add label";
        // POST /repos/{o}/{r}/issues/{number}/labels { labels: [name] } → add the
        // label by name.
        let req = self
            .agent
            .post(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/labels",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "labels": [name] })).map(|_| ())
    }

    fn remove_label(&self, repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
        let stage = "remove label";
        // DELETE /repos/{o}/{r}/issues/{number}/labels/{name} → remove ONE label by
        // name (the bare `…/labels` path would clear ALL labels — never used).
        let req = self
            .agent
            .delete(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/labels/{}",
                repo.owner,
                repo.name,
                encode_segment(name)
            )))
            .set("Authorization", &self.auth_header());
        body(stage, req.call()).map(|_| ())
    }

    fn list_issue_comments(
        &self,
        repo: &Repo,
        index: u64,
    ) -> Result<Vec<IssueComment>, GithubError> {
        let stage = "list comments";
        // GET /repos/{o}/{r}/issues/{number}/comments → top-level discussion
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

    fn post_comment(&self, repo: &Repo, index: u64, text: &str) -> Result<(), GithubError> {
        let stage = "post comment";
        // POST /repos/{o}/{r}/issues/{number}/comments { body } → a top-level
        // comment (a PR is an issue, so its comments live on this path).
        let req = self
            .agent
            .post(&self.url(&format!(
                "/repos/{}/{}/issues/{index}/comments",
                repo.owner, repo.name
            )))
            .set("Authorization", &self.auth_header());
        send_json(stage, req, &json!({ "body": text })).map(|_| ())
    }

    fn list_pull_reviews(&self, repo: &Repo, index: u64) -> Result<Vec<Review>, GithubError> {
        let stage = "list reviews";
        // GET /repos/{o}/{r}/pulls/{number}/reviews → the PR's reviews.
        let body = self.get(
            stage,
            &format!("/repos/{}/{}/pulls/{index}/reviews", repo.owner, repo.name),
        )?;
        parse_reviews(stage, &body)
    }
}

// --- Pure parsing (no network): JSON shapes + RFC-3339 timestamps. -----------

fn decode(stage: &'static str, body: &str) -> Result<Value, GithubError> {
    serde_json::from_str(body).map_err(|e| decode_err(stage, &e.to_string()))
}

fn decode_err(stage: &'static str, reason: &str) -> GithubError {
    GithubError::Decode {
        stage,
        reason: reason.to_string(),
    }
}

fn as_array<'a>(
    stage: &'static str,
    value: &'a Value,
    what: &str,
) -> Result<&'a Vec<Value>, GithubError> {
    value
        .as_array()
        .ok_or_else(|| decode_err(stage, &format!("expected an array of {what}")))
}

/// Parse the `GET /user` response into a [`User`].
pub fn parse_user(stage: &'static str, body: &str) -> Result<User, GithubError> {
    let value = decode(stage, body)?;
    value_to_user(&value).ok_or_else(|| decode_err(stage, "user missing login"))
}

/// Parse an issues array into [`Issue`]s, dropping the pull requests GitHub folds
/// into `GET /issues` (see [`is_pull_request`]). The single-issue re-read
/// ([`parse_issue`]) keeps them: the PR-review trigger claims through that path.
pub fn parse_issues(stage: &'static str, body: &str) -> Result<Vec<Issue>, GithubError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "issues")?
        .iter()
        .filter(|v| !is_pull_request(v))
        .filter_map(value_to_issue)
        .collect())
}

/// Whether an issues-list entry is really a pull request. GitHub's REST API states
/// every PR is an issue, and marks the ones that are by hanging a `pull_request`
/// member off the entry; a plain issue omits the key. An explicit `null` there is
/// read as the omission it stands for, so a serializer that writes every field
/// does not cost the repo its whole issue intake.
fn is_pull_request(v: &Value) -> bool {
    v.get("pull_request").is_some_and(|pr| !pr.is_null())
}

/// Parse a single-issue response into an [`Issue`].
pub fn parse_issue(stage: &'static str, body: &str) -> Result<Issue, GithubError> {
    let value = decode(stage, body)?;
    value_to_issue(&value).ok_or_else(|| decode_err(stage, "issue missing number"))
}

/// Parse a pulls array into [`PullRequest`]s.
pub fn parse_pulls(stage: &'static str, body: &str) -> Result<Vec<PullRequest>, GithubError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "pulls")?
        .iter()
        .filter_map(value_to_pull)
        .collect())
}

/// Parse an issue-comments array into [`IssueComment`]s.
pub fn parse_comments(stage: &'static str, body: &str) -> Result<Vec<IssueComment>, GithubError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "comments")?
        .iter()
        .filter_map(value_to_comment)
        .collect())
}

/// Parse a reviews array into [`Review`]s.
pub fn parse_reviews(stage: &'static str, body: &str) -> Result<Vec<Review>, GithubError> {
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

/// A GitHub label is either a string or an object with a `name`; either way we keep
/// only its name (removal is by name).
fn value_to_label_name(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    v.get("name").and_then(Value::as_str).map(str::to_string)
}

fn value_to_issue(v: &Value) -> Option<Issue> {
    let number = v.get("number")?.as_u64()?;
    let labels = v
        .get("labels")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_label_name).collect())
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

/// Parse an RFC-3339 / ISO-8601 timestamp into a [`SystemTime`], dependency-free.
///
/// Handles the forms GitHub emits: `2026-06-27T12:34:56Z`, a numeric offset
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
    //! An in-memory [`GithubClient`] (test-only). No network: every trigger and
    //! settings test drives this mock; the real [`Github`] HTTP code is exercised
    //! only against the loopback `Stub` below.

    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A recorded mutation against the mock forge, for assertions.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Action {
        /// Assignees were added to an issue (additive).
        AddAssignees {
            /// The issue/PR number.
            index: u64,
            /// The logins added.
            assignees: Vec<String>,
        },
        /// Assignees were removed from an issue.
        RemoveAssignees {
            /// The issue/PR number.
            index: u64,
            /// The logins removed.
            assignees: Vec<String>,
        },
        /// A label was added to an issue.
        Label {
            /// The issue/PR number.
            index: u64,
            /// The label name added.
            name: String,
        },
        /// A label was removed from an issue (by name — never the all-clearing path).
        Unlabel {
            /// The issue/PR number.
            index: u64,
            /// The label name removed.
            name: String,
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
    /// be injected on the next `add_assignees` to exercise the lost-race path.
    #[derive(Default)]
    pub struct MockClient {
        me: Mutex<String>,
        issues: Mutex<Vec<Issue>>,
        pulls: Mutex<Vec<PullRequest>>,
        comments: Mutex<HashMap<u64, Vec<IssueComment>>>,
        reviews: Mutex<HashMap<u64, Vec<Review>>>,
        actions: Mutex<Vec<Action>>,
        fail_stage: Mutex<Option<&'static str>>,
        panic_stage: Mutex<Option<&'static str>>,
        /// When set, the next `add_assignees` also assigns this rival login (the
        /// concurrent-claim race: our add lands, but a rival is now assigned too).
        rival_on_add: Mutex<Option<String>>,
    }

    impl MockClient {
        /// A fresh forge whose authenticated user is `me`.
        pub fn new(me: &str) -> Self {
            let c = Self::default();
            *lock(&c.me) = me.to_string();
            c
        }

        /// Seed an issue (open, with the given labels and no assignees).
        pub fn add_issue(&self, number: u64, title: &str, body: &str, labels: &[&str]) {
            lock(&self.issues).push(Issue {
                number,
                title: title.to_string(),
                body: body.to_string(),
                state: "open".to_string(),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                assignees: Vec::new(),
            });
        }

        /// Seed an open PR authored by `author`, on head branch `head`. GitHub
        /// models a PR as an issue too, so a matching open issue entry is seeded so
        /// the assignee/label claim (which acts on the issue number) finds it.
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
            lock(&self.comments)
                .entry(index)
                .or_default()
                .push(IssueComment {
                    id,
                    body: format!("comment {id}"),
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

        /// Arm a concurrent rival: the next `add_assignees` also assigns `rival`, so
        /// the claim re-read loses the race.
        pub fn rival_claims_next(&self, rival: &str) {
            *lock(&self.rival_on_add) = Some(rival.to_string());
        }

        /// The recorded mutations, in order.
        pub fn actions(&self) -> Vec<Action> {
            lock(&self.actions).clone()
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

        fn guard(&self, stage: &'static str) -> Result<(), GithubError> {
            if *lock(&self.panic_stage) == Some(stage) {
                panic!("mock github panic at stage '{stage}'");
            }
            if *lock(&self.fail_stage) == Some(stage) {
                Err(GithubError::Transport {
                    stage,
                    reason: "mock failure".into(),
                })
            } else {
                Ok(())
            }
        }
    }

    impl GithubClient for MockClient {
        fn current_user(&self) -> Result<User, GithubError> {
            self.guard("current user")?;
            Ok(User {
                login: lock(&self.me).clone(),
            })
        }

        fn list_issues(
            &self,
            _repo: &Repo,
            state: &str,
            labels: &str,
        ) -> Result<Vec<Issue>, GithubError> {
            self.guard("list issues")?;
            Ok(lock(&self.issues)
                .iter()
                .filter(|i| state == "all" || i.state == state)
                .filter(|i| labels.is_empty() || i.has_label(labels))
                .cloned()
                .collect())
        }

        fn list_open_pulls(&self, _repo: &Repo) -> Result<Vec<PullRequest>, GithubError> {
            self.guard("list pulls")?;
            Ok(lock(&self.pulls).clone())
        }

        fn get_issue(&self, _repo: &Repo, index: u64) -> Result<Issue, GithubError> {
            self.guard("get issue")?;
            lock(&self.issues)
                .iter()
                .find(|i| i.number == index)
                .cloned()
                .ok_or(GithubError::Status {
                    stage: "get issue",
                    status: 404,
                })
        }

        fn add_assignees(
            &self,
            _repo: &Repo,
            index: u64,
            assignees: &[String],
        ) -> Result<(), GithubError> {
            self.guard("add assignees")?;
            let rival = lock(&self.rival_on_add).take();
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                // Additive: add each login not already present.
                for login in assignees {
                    if !issue.assignees.iter().any(|u| &u.login == login) {
                        issue.assignees.push(User {
                            login: login.clone(),
                        });
                    }
                }
                // A concurrent rival lands alongside us — the lost race the claim
                // re-read must detect.
                if let Some(rival) = rival {
                    if !issue.assignees.iter().any(|u| u.login == rival) {
                        issue.assignees.push(User { login: rival });
                    }
                }
            }
            lock(&self.actions).push(Action::AddAssignees {
                index,
                assignees: assignees.to_vec(),
            });
            Ok(())
        }

        fn remove_assignees(
            &self,
            _repo: &Repo,
            index: u64,
            assignees: &[String],
        ) -> Result<(), GithubError> {
            self.guard("remove assignees")?;
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                issue.assignees.retain(|u| !assignees.contains(&u.login));
            }
            lock(&self.actions).push(Action::RemoveAssignees {
                index,
                assignees: assignees.to_vec(),
            });
            Ok(())
        }

        fn set_state(&self, _repo: &Repo, index: u64, state: &str) -> Result<(), GithubError> {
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

        fn add_label(&self, _repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
            self.guard("add label")?;
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                if !issue.has_label(name) {
                    issue.labels.push(name.to_string());
                }
            }
            lock(&self.actions).push(Action::Label {
                index,
                name: name.to_string(),
            });
            Ok(())
        }

        fn remove_label(&self, _repo: &Repo, index: u64, name: &str) -> Result<(), GithubError> {
            self.guard("remove label")?;
            if let Some(issue) = lock(&self.issues).iter_mut().find(|i| i.number == index) {
                issue.labels.retain(|l| l != name);
            }
            lock(&self.actions).push(Action::Unlabel {
                index,
                name: name.to_string(),
            });
            Ok(())
        }

        fn list_issue_comments(
            &self,
            _repo: &Repo,
            index: u64,
        ) -> Result<Vec<IssueComment>, GithubError> {
            self.guard("list comments")?;
            Ok(lock(&self.comments)
                .get(&index)
                .cloned()
                .unwrap_or_default())
        }

        fn post_comment(&self, _repo: &Repo, index: u64, text: &str) -> Result<(), GithubError> {
            self.guard("post comment")?;
            lock(&self.actions).push(Action::Comment {
                index,
                body: text.to_string(),
            });
            Ok(())
        }

        fn list_pull_reviews(&self, _repo: &Repo, index: u64) -> Result<Vec<Review>, GithubError> {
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
    fn add_assignees_is_additive_and_reread_reflects_it() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.add_assignees(&repo(), 7, &["me".into()]).unwrap();
        c.add_assignees(&repo(), 7, &["human".into()]).unwrap();
        assert_eq!(
            c.assignees_of(7),
            vec!["me".to_string(), "human".to_string()]
        );
    }

    #[test]
    fn rival_injection_adds_a_rival_alongside_us() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.rival_claims_next("rival");
        c.add_assignees(&repo(), 7, &["me".into()]).unwrap();
        let issue = c.get_issue(&repo(), 7).unwrap();
        assert!(issue.assignees.iter().any(|u| u.login == "me"));
        assert!(issue.assignees.iter().any(|u| u.login == "rival"));
    }

    #[test]
    fn label_add_then_remove_by_name() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        c.add_label(&repo(), 7, "afkd/claimed").unwrap();
        assert!(c.has_label(7, "afkd/claimed"));
        c.remove_label(&repo(), 7, "afkd/claimed").unwrap();
        assert!(!c.has_label(7, "afkd/claimed"));
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Unlabel { name, .. } if name == "afkd/claimed")));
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
    fn github_api_base_resolves_cloud_and_ghes() {
        // Cloud spellings all collapse to api.github.com.
        assert_eq!(github_api_base(""), "https://api.github.com");
        assert_eq!(github_api_base("github.com"), "https://api.github.com");
        assert_eq!(
            github_api_base("https://github.com"),
            "https://api.github.com"
        );
        assert_eq!(
            github_api_base("http://github.com"),
            "https://api.github.com"
        );
        // A GHES host lives under /api/v3, scheme preserved (else https prepended).
        assert_eq!(
            github_api_base("ghe.example.com"),
            "https://ghe.example.com/api/v3"
        );
        assert_eq!(
            github_api_base("https://ghe.example.com/"),
            "https://ghe.example.com/api/v3"
        );
        assert_eq!(
            github_api_base("http://ghe.example.com"),
            "http://ghe.example.com/api/v3"
        );
    }

    #[test]
    fn parse_rfc3339_handles_z_offset_and_fractional() {
        // 2021-01-01T00:00:00Z = 1609459200.
        let z = parse_rfc3339("2021-01-01T00:00:00Z").unwrap();
        assert_eq!(z, UNIX_EPOCH + Duration::from_secs(1_609_459_200));
        let off = parse_rfc3339("2021-01-01T02:00:00+02:00").unwrap();
        assert_eq!(off, z);
        let neg = parse_rfc3339("2020-12-31T19:00:00-05:00").unwrap();
        assert_eq!(neg, z);
        let frac = parse_rfc3339("2021-01-01T00:00:00.123456Z").unwrap();
        assert_eq!(frac, z);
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
        assert!(parse_rfc3339("1970-01-01T00:00:00+01:00").is_none());
    }

    #[test]
    fn parse_rfc3339_reads_a_bare_time_with_no_designator_as_utc() {
        // No `Z`/`+`/`-` designator ⇒ zero offset (read as UTC).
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
    fn parse_issues_reads_a_bare_string_label() {
        // GitHub's REST issues carry labels as `{ "name": … }` objects, but
        // `value_to_label_name` also accepts a bare string (the shape some search/expand
        // responses use); a label that is neither is dropped rather than faulting the parse.
        let body = r#"[
            {"number":4,"title":"Fix","body":"do it","state":"open",
             "labels":["afkd/ready", 7],
             "assignees":[]}
        ]"#;
        let issues = parse_issues("list issues", body).unwrap();
        assert_eq!(issues.len(), 1);
        assert!(
            issues[0].has_label("afkd/ready"),
            "a bare-string label resolves to its own text"
        );
    }

    #[test]
    fn parse_issues_drops_the_pull_requests_github_folds_into_the_list() {
        // A realistic `GET /issues` page: a rich issue (object labels, an assignee, a
        // multi-line unicode body), a PR carrying the *same* source label — GitHub
        // marks it with a `pull_request` member — and a second issue after it, so the
        // filter is proven not to truncate the rest of the page. That last one spells
        // the member out as `null`, the shape a write-every-field serializer emits
        // for an issue.
        let body = r#"[
            {"number":4,"title":"Räkna om båten","state":"open",
             "body":"Steg ett\n\n- [ ] mät\n- [ ] räkna 📐\n",
             "labels":[{"id":9,"name":"afkd/ready"},{"id":10,"name":"bug"}],
             "assignees":[{"login":"bot"}]},
            {"number":5,"title":"Fix the boat","state":"open","body":"",
             "labels":[{"id":9,"name":"afkd/ready"}],"assignees":[],
             "pull_request":{"url":"https://api.github.com/repos/acme/widgets/pulls/5",
                             "html_url":"https://github.com/acme/widgets/pull/5"}},
            {"number":6,"title":"Also mine","state":"open","body":"plain",
             "labels":[{"id":9,"name":"afkd/ready"}],"assignees":[],
             "pull_request":null}
        ]"#;
        let issues = parse_issues("list issues", body).unwrap();
        assert_eq!(
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![4, 6],
            "the labelled PR is dropped; both real issues survive"
        );
        assert_eq!(issues[0].body, "Steg ett\n\n- [ ] mät\n- [ ] räkna 📐\n");
        assert_eq!(issues[0].assignees[0].login, "bot");
        // The single-issue re-read the PR trigger claims through is untouched.
        let pr = parse_issue(
            "get issue",
            r#"{"number":5,"title":"Fix the boat","state":"open","body":"",
                "pull_request":{"url":"https://api.github.com/repos/acme/widgets/pulls/5"}}"#,
        )
        .unwrap();
        assert_eq!(pr.number, 5);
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
        let err = parse_issues("list issues", r#"{"not":"array"}"#).unwrap_err();
        assert!(matches!(err, GithubError::Decode { .. }));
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
    fn github_error_stage_is_reported_for_every_variant() {
        assert_eq!(
            GithubError::Status {
                stage: "list issues",
                status: 500
            }
            .stage(),
            "list issues"
        );
        assert_eq!(
            GithubError::Transport {
                stage: "get issue",
                reason: "x".into()
            }
            .stage(),
            "get issue"
        );
        assert_eq!(
            GithubError::Decode {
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
    //! The real [`Github`] HTTP client's request construction, exercised against a
    //! loopback `Stub` (a local socket — **no external network**). Each test pins
    //! one endpoint's method + path so every cited path has a test in the one place
    //! the paths live. The stub is pointed at a raw loopback base, so the paths read
    //! as the cloud shape (`/repos/…`, no `/api` prefix).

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
    /// the captured request back, driving the real [`Github`] code over a socket.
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

        fn client(&self, token: &str) -> Github {
            Github::with_base(&self.base, token)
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
    fn current_user_gets_user_with_bearer_auth() {
        let stub = Stub::serve(ok_json(r#"{"login":"bot"}"#));
        let client = stub.client("SECRET");
        let user = client.current_user().unwrap();
        assert_eq!(user.login, "bot");
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/user");
        assert_eq!(
            req.header("authorization").as_deref(),
            Some("Bearer SECRET")
        );
    }

    #[test]
    fn list_issues_builds_the_cloud_repos_path_with_state_and_labels() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_issues(&repo(), "open", "afkd/ready").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        // Cloud repo paths hang directly off the API root — no `/api` prefix.
        assert_eq!(req.path(), "/repos/acme/widgets/issues");
        assert!(req.has_query("state", "open"));
        assert!(req.has_query("labels", "afkd/ready"));
    }

    #[test]
    fn list_issues_over_the_wire_hands_back_issues_only() {
        // The whole seam, over a socket: a `GET /issues` page that mixes a real issue
        // and a source-labelled PR yields only the issue, so no PR ever reaches the
        // issue trigger's eligibility check.
        let stub = Stub::serve(ok_json(
            r#"[{"number":41,"title":"Räkna om båten","state":"open",
                 "body":"Steg ett\n\n- [ ] mät 📐\n",
                 "labels":[{"name":"afkd/ready"}],"assignees":[{"login":"bot"}]},
                {"number":42,"title":"Fix the boat","state":"open","body":"",
                 "labels":[{"name":"afkd/ready"}],"assignees":[],
                 "pull_request":{"html_url":"https://github.com/acme/widgets/pull/42"}}]"#,
        ));
        let client = stub.client("t");
        let issues = client.list_issues(&repo(), "open", "afkd/ready").unwrap();
        assert_eq!(
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![41]
        );
        assert_eq!(stub.captured().path(), "/repos/acme/widgets/issues");
    }

    #[test]
    fn list_open_pulls_sends_state_open() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_open_pulls(&repo()).unwrap();
        let req = stub.captured();
        assert_eq!(req.path(), "/repos/acme/widgets/pulls");
        assert!(req.has_query("state", "open"));
    }

    #[test]
    fn get_issue_reads_the_number_path() {
        let stub = Stub::serve(ok_json(r#"{"number":5,"title":"T","state":"open"}"#));
        let client = stub.client("t");
        let issue = client.get_issue(&repo(), 5).unwrap();
        assert_eq!(issue.number, 5);
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5");
    }

    #[test]
    fn add_assignees_posts_the_dedicated_assignees_path() {
        let stub = Stub::serve(ok_json(r#"{"number":5}"#));
        let client = stub.client("t");
        client
            .add_assignees(&repo(), 5, &["bot".to_string()])
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5/assignees");
        assert!(req.body.contains("assignees"));
        assert!(req.body.contains("bot"));
    }

    #[test]
    fn remove_assignees_deletes_the_dedicated_assignees_path() {
        let stub = Stub::serve(ok_json(r#"{"number":5}"#));
        let client = stub.client("t");
        client
            .remove_assignees(&repo(), 5, &["bot".to_string()])
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "DELETE");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5/assignees");
        assert!(req.body.contains("bot"));
    }

    #[test]
    fn set_state_patches_the_state_body() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client.set_state(&repo(), 5, "closed").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PATCH");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5");
        assert!(req.body.contains("closed"));
    }

    #[test]
    fn add_label_posts_the_labels_body() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.add_label(&repo(), 5, "afkd/claimed").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5/labels");
        assert!(req.body.contains("afkd/claimed"));
    }

    #[test]
    fn remove_label_deletes_the_labels_slash_name_path() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        // A label name with a `/` URL-encodes in the path segment.
        client.remove_label(&repo(), 5, "afkd/ready").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "DELETE");
        // The single-label, by-name path — NOT the bare all-clearing `…/labels`.
        assert_eq!(
            req.path(),
            "/repos/acme/widgets/issues/5/labels/afkd%2Fready"
        );
        assert_ne!(req.path(), "/repos/acme/widgets/issues/5/labels");
        assert!(
            req.path().ends_with("/afkd%2Fready"),
            "removal must target /{{name}}: {}",
            req.path()
        );
    }

    #[test]
    fn list_issue_comments_reads_the_comments_path() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_issue_comments(&repo(), 5).unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5/comments");
    }

    #[test]
    fn post_comment_posts_the_body() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client.post_comment(&repo(), 5, "handled by afkd").unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/repos/acme/widgets/issues/5/comments");
        assert!(req.body.contains("handled by afkd"));
    }

    #[test]
    fn list_pull_reviews_reads_the_reviews_path() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_pull_reviews(&repo(), 5).unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/repos/acme/widgets/pulls/5/reviews");
    }

    #[test]
    fn non_success_status_maps_to_status_error_tagged_with_stage() {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let stub = Stub::serve(resp);
        let client = stub.client("t");
        let err = client.get_issue(&repo(), 9).unwrap_err();
        assert!(matches!(
            err,
            GithubError::Status {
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
        // and returns an `io::Error` — mapped to `GithubError::Decode`.
        "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nContent-Type: application/json\r\n\r\n{"
            .to_string()
    }

    /// A bare `500` with no body — a forge fault mid-request, distinct from the `404`
    /// eligibility miss above. Drives the `?`-propagation early-return of the two
    /// GET-then-parse methods (`list_issue_comments`/`list_pull_reviews`).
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
                GithubError::Decode {
                    stage: "current user",
                    ..
                }
            ),
            "a truncated body must map to a staged Decode error, got {err:?}"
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
                GithubError::Status {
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
                GithubError::Status {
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
        let client = Github::with_base(format!("http://127.0.0.1:{port}"), token);
        let err = client.current_user().unwrap_err();
        let GithubError::Transport { reason, .. } = &err else {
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
