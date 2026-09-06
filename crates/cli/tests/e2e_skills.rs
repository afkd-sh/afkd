//! End-to-end **bundled-skill write-back** tests: the repo's stdlib-only Python
//! skills (`skills/<vendor>/<action>.py`) driven against the `common::loopback`
//! forge/bot stub, with the skill's documented base-URL override
//! (`GITEA_BASE_URL` / `TELEGRAM_API_BASE`) pointed at `127.0.0.1:PORT`. This is
//! the strongest **hermetic** seam for the skill layer: every runtime worker provider
//! spawns a real vendor binary (matrix `interp-seam`), so a full trigger→agent→skill
//! drive through the binary is not reachable without a live agent; instead each
//! skill is invoked directly the way it documents for tests, and its observable
//! behaviour — exit code, a stdout marker, and the request the stub actually
//! received — is asserted. The pipeline-reaches-the-skill half is recorded as
//! future work in `docs/test-coverage-matrix.md`.
//!
//! Every test **gates on `python3`** (skips loudly via [`python3_available`], the
//! `git_available` idiom), so a python-less CI image stays green rather than
//! failing. The interpreter is invoked by **absolute path** ([`python3_path`]) so
//! the child's `PATH` is controlled independently — needed to make `git`
//! present-via-stub (`open_pr` success) or absent (its missing-dep failure) while
//! python still runs. No `wait_or_kill`: a skill is a short one-shot, not a
//! supervised daemon, so we read the loopback capture directly after it exits
//! (race-free — the stub writes its response before the process returns).

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::loopback::Loopback;
use common::*;

/// Run a skill script (`skills/<rel>`) by absolute-path python3, with `PATH`
/// pointed at `bin` (a controlled dir), `env` wired, and `args` passed through.
/// Returns the collected output. `PATH` is set explicitly so a subprocess the
/// skill shells out to (`git`) resolves against `bin`, not the host.
fn run_skill(rel: &str, bin: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    run_skill_in(rel, None, bin, env, args)
}

/// [`run_skill`], with the child's working directory pinned to `cwd` when given
/// (else inherited) — for a skill whose *cwd-independence* is the thing asserted.
///
/// `AFKD_SCRATCH_DIR` is cleared before `env` is applied: a skill's view of scratch
/// must come from the test, not from the ambient environment. `cargo test` may
/// itself run as a step of an afkd run, which exports the variable into every
/// child — so a test for the unset case would otherwise silently be a test of
/// whatever run is driving it. Every call site that needs the variable passes it.
fn run_skill_in(
    rel: &str,
    cwd: Option<&Path>,
    bin: &Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(python3_path());
    cmd.arg(skill_path(rel))
        .args(args)
        .env("PATH", bin)
        .env_remove("AFKD_SCRATCH_DIR");
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("run skill script")
}

/// The stdout of `out` as a lossy string, for substring assertions.
fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The stderr of `out` as a lossy string, for substring assertions.
fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A stub `git` on a fresh `PATH` dir: `rev-parse --abbrev-ref HEAD` answers a
/// branch name, everything else (the `push`) exits 0. The same test-double
/// discipline the loopback applies to HTTP — a controlled input at a real seam —
/// so `open_pr`'s observable *PR-API* behaviour is asserted while the push is
/// neutralised (its real git-smart-HTTP half is flagged future work in the matrix).
fn bin_with_stub_git() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::TempDir::new().expect("tempdir for a stub git");
    let git = bin.path().join("git");
    std::fs::write(
        &git,
        "#!/bin/sh\nif [ \"$1\" = rev-parse ]; then echo feature-branch; fi\nexit 0\n",
    )
    .expect("write stub git");
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    bin
}

// --- gitea write-back --------------------------------------------------------

/// `post_comment.py` POSTs the comment to the forge's issue/PR comments endpoint
/// and reports it — asserted by the request the loopback received (the comment
/// body) plus the skill's stdout marker.
#[test]
fn gitea_post_comment_posts_the_comment_to_the_forge() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues/7/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/post_comment.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &["looks good"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted a comment to acme/widgets#7"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/issues/7/comments", "looks good"),
        "the forge received the comment body"
    );
}

/// `list_comments.py` GETs the thread and renders each comment — asserted by the
/// comment body appearing on stdout and the read request the loopback received.
#[test]
fn gitea_list_comments_prints_the_thread() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v1/repos/acme/widgets/issues/7/comments",
            r#"[{"user":{"login":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/list_comments.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("ship it"),
        "the rendered thread carries the comment body; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw("GET", "/issues/7/comments"),
        "the forge was read for the thread"
    );
}

/// `open_pr.py` resolves the branch and pushes (both via a stub `git`), then POSTs
/// the pull request — asserted by the create request carrying the title and the
/// `Closes #N` issue link the skill embeds. The push is neutralised by the stub;
/// its real git-smart-HTTP half is flagged future work in the matrix.
#[test]
fn gitea_open_pr_opens_a_pull_request_against_the_forge() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/pulls", r#"{"number":9}"#)
        .start();
    let bin = bin_with_stub_git();

    let out = run_skill(
        "gitea/open_pr.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_ISSUE_NUMBER", "7"),
        ],
        &["Fix the bug"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("POST", "/pulls", "Fix the bug"),
        "the PR was opened with the title"
    );
    assert!(
        forge.saw_body("POST", "/pulls", "Closes #7"),
        "the PR body links back to the originating issue"
    );
}

/// Missing-dep layer (b): with valid credentials but **no `git` on `PATH`**,
/// `open_pr.py` reaches its `git` call and fails observably — a non-zero exit with
/// `git` on stderr, not silence. Deliberately loose (non-zero + mentions `git`) so
/// it is not brittle across Python versions (the failure is a `FileNotFoundError`).
#[test]
fn gitea_open_pr_without_git_on_path_fails_observably() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/pulls", r#"{"number":9}"#)
        .start();
    // An empty PATH: python is located by absolute path, but `git` cannot resolve.
    let bin = tempfile::TempDir::new().expect("tempdir for an empty PATH");

    let out = run_skill(
        "gitea/open_pr.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_ISSUE_NUMBER", "7"),
        ],
        &["t"],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "a missing host dep must not pass silently"
    );
    assert!(
        stderr_of(&out).contains("git"),
        "the absent host dep surfaces `git` on stderr; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/pulls"),
        "the PR is never created when the branch push cannot even be attempted"
    );
}

/// `create_issue.py` with neither enqueue flag files an **inert** issue: exactly one
/// request, the create, carrying no assignees and no labels. Nothing hands it back to
/// afkd, so nobody starts work on it — the default, and the "file it, don't work on
/// it" case.
#[test]
fn gitea_create_issue_files_an_inert_issue() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues", r#"{"number":14}"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/create_issue.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
        ],
        &["Batch the user loader's N+1", "--body", "one query per row"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("#14") && stdout_of(&out).contains("nobody will work on it yet"),
        "the skill states the issue is inert; stdout=\n{}",
        stdout_of(&out)
    );

    let seen = forge.captured();
    assert_eq!(seen.len(), 1, "only the create is issued; saw {seen:?}");
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path(), "/api/v1/repos/acme/widgets/issues");
    assert!(
        !seen[0].body.contains("assignees") && !seen[0].body.contains("labels"),
        "an inert issue is created with neither enqueue signal; body={}",
        seen[0].body
    );
}

/// `create_issue.py --assign-me --label` hands the issue back to afkd. Both signals
/// are applied after the create, in order: labels, then the assignment that (alone)
/// makes the trigger claim it.
#[test]
fn gitea_create_issue_assigns_and_labels_when_asked() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .post("/api/v1/repos/acme/widgets/issues", r#"{"number":14}"#)
        .post("/api/v1/repos/acme/widgets/issues/14/labels", "{}")
        .patch("/api/v1/repos/acme/widgets/issues/14", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/create_issue.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
        ],
        &[
            "Batch the user loader's N+1",
            "--assign-me",
            "--label",
            "afkd/ready",
        ],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("afkd will pick it up"),
        "the skill states the issue is enqueued; stdout=\n{}",
        stdout_of(&out)
    );

    let seen = forge.captured();
    let calls: Vec<_> = seen.iter().map(|c| (c.method.as_str(), c.path())).collect();
    assert_eq!(
        calls,
        vec![
            ("GET", "/api/v1/user"),
            ("POST", "/api/v1/repos/acme/widgets/issues"),
            ("POST", "/api/v1/repos/acme/widgets/issues/14/labels"),
            ("PATCH", "/api/v1/repos/acme/widgets/issues/14"),
        ],
        "the assignment lands last, after the labels"
    );
    assert!(
        forge.saw_body("POST", "/issues/14/labels", r#""labels": ["afkd/ready"]"#),
        "labels are applied by name, the shape `add_label` sends"
    );
    assert!(
        forge.saw_body("PATCH", "/issues/14", r#""assignees": ["bot"]"#),
        "the bot resolved from GET /user is the assignee"
    );
}

/// The ordering property: when the labels fail (an undefined label name — Gitea never
/// creates one), the issue is **never assigned**. Assignment alone enqueues it, so
/// assigning after a failed label would hand afkd an issue carrying the wrong labels.
/// The issue is left open but inert, and the failure names it so a human can triage.
#[test]
fn gitea_create_issue_does_not_assign_when_labeling_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/api/v1/user", r#"{"login":"bot"}"#)
        .post("/api/v1/repos/acme/widgets/issues", r#"{"number":14}"#)
        .route(
            "POST",
            "/api/v1/repos/acme/widgets/issues/14/labels",
            422,
            "{}",
        )
        .patch("/api/v1/repos/acme/widgets/issues/14", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/create_issue.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
        ],
        &["Batch the N+1", "--assign-me", "--label", "afkd/undefined"],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "a failed label must not pass silently"
    );
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("#14") && stderr.contains("will NOT be picked up"),
        "the failure names the created issue and its fate; stderr=\n{stderr}"
    );
    assert!(
        !forge.saw("PATCH", "/issues/14"),
        "the issue is never assigned once its labels failed"
    );
}

/// The provenance footer links the follow-up back to the PR the run was working on,
/// read from the same env the comment helpers use — and `--no-footer` suppresses it,
/// leaving the agent's body verbatim.
#[test]
fn gitea_create_issue_footer_links_the_source_pr() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let create = |forge: &Loopback, args: &[&str]| {
        run_skill(
            "gitea/create_issue.py",
            bin.path(),
            &[
                ("GITEA_BASE_URL", forge.base_url()),
                ("GITEA_TOKEN", "PAT"),
                ("GITEA_REPO", "acme/widgets"),
                ("GITEA_PR_NUMBER", "7"),
            ],
            args,
        )
    };

    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues", r#"{"number":14}"#)
        .start();
    let out = create(&forge, &["Batch the N+1", "--body", "one query per row"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("POST", "/issues", r"one query per row\n\nFiled from #7."),
        "the body ends in a backlink to the PR the follow-up was filed from; saw {:?}",
        forge.captured()
    );

    let bare = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues", r#"{"number":15}"#)
        .start();
    let out = create(
        &bare,
        &[
            "Batch the N+1",
            "--body",
            "one query per row",
            "--no-footer",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        !bare.saw_body("POST", "/issues", "Filed from"),
        "--no-footer leaves the agent's body verbatim; saw {:?}",
        bare.captured()
    );
}

/// `list_attachments.py` enumerates the issue/PR's assets AND each comment's
/// assets — asserted by both asset ids/names on stdout and the comment-assets GET
/// the loopback saw (proving comment assets are fetched, not just the issue's).
#[test]
fn gitea_list_attachments_lists_issue_and_comment_assets() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v1/repos/acme/widgets/issues/7/assets",
            r#"[{"id":1,"name":"log.txt","size":12,"browser_download_url":"{{BASE}}/x/1"}]"#,
        )
        .get(
            "/api/v1/repos/acme/widgets/issues/7/comments",
            r#"[{"id":100}]"#,
        )
        .get(
            "/api/v1/repos/acme/widgets/issues/comments/100/assets",
            r#"[{"id":2,"name":"shot.png","size":34,"browser_download_url":"{{BASE}}/x/2"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/list_attachments.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("log.txt") && stdout.contains("shot.png"),
        "both the issue and the comment asset are listed; stdout=\n{stdout}"
    );
    assert!(
        forge.saw("GET", "/issues/7/assets"),
        "the issue's own assets were read"
    );
    assert!(
        forge.saw("GET", "/issues/comments/100/assets"),
        "each comment's assets were read too"
    );
}

/// An issue/PR with no assets and no comments is success, not an error:
/// `list_attachments.py` prints a single `no attachments on …` line and exits 0.
#[test]
fn gitea_list_attachments_empty_is_success() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/api/v1/repos/acme/widgets/issues/7/assets", "[]")
        .get("/api/v1/repos/acme/widgets/issues/7/comments", "[]")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/list_attachments.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("no attachments on acme/widgets#7"),
        "the empty case is a clean success line; stdout=\n{}",
        stdout_of(&out)
    );
}

/// A non-2xx on the assets read is a non-zero exit — and the token value never
/// appears on stdout/stderr (it rides only the Authorization header).
#[test]
fn gitea_list_attachments_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route(
            "GET",
            "/api/v1/repos/acme/widgets/issues/7/assets",
            401,
            "{}",
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/list_attachments.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "supersecret"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &[],
    );

    assert_ne!(out.status.code(), Some(0), "a 401 must fail the read");
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `fetch_attachment.py` re-enumerates the assets, locates the id, and downloads
/// its `browser_download_url` with the same `token` Authorization header (single
/// auth shape) — asserted by the file landing under `attachments/` with the served
/// bytes (its name basenamed, so a crafted `sub/…` cannot escape) and the header.
#[test]
fn gitea_fetch_attachment_downloads_into_scratch() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v1/repos/acme/widgets/issues/7/assets",
            r#"[{"id":1,"name":"sub/log.txt","size":12,"browser_download_url":"{{BASE}}/attachments/uuid"}]"#,
        )
        .get("/api/v1/repos/acme/widgets/issues/7/comments", "[]")
        .get("/attachments/uuid", "the log bytes")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "gitea/fetch_attachment.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &["1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    // The name `sub/log.txt` is basenamed, so it lands directly under attachments/.
    let dest = scratch.path().join("attachments").join("log.txt");
    assert!(
        stdout_of(&out).contains("attachments/log.txt"),
        "the written path is reported; stdout=\n{}",
        stdout_of(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&dest).expect("the asset was written"),
        "the log bytes"
    );
    assert!(
        forge.saw_header("GET", "/attachments", "Authorization", "token"),
        "the download authenticates with the same token header (single auth shape)"
    );
}

/// A missing asset id is the argparse-style non-zero exit BEFORE any network —
/// nothing is fetched (mirrors `trello_list_cards_requires_a_list_id_and_reads_it`).
#[test]
fn gitea_fetch_attachment_requires_an_asset_id() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/api/v1/repos/acme/widgets/issues/7/assets", "[]")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "gitea/fetch_attachment.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "a missing asset id must not fetch"
    );
    assert!(
        !forge.saw("GET", "/issues/7/assets"),
        "argparse rejects the missing id before any network"
    );
}

/// `post_attachment.py` uploads a `multipart/form-data` body with the file bytes
/// in the `attachment` field (Gitea's field) and the display name in the `?name=`
/// query param — asserted by `saw_body`, the captured body's field name, and the
/// captured target's query.
#[test]
fn gitea_post_attachment_uploads_attachment_field() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post(
            "/api/v1/repos/acme/widgets/issues/7/assets",
            r#"{"id":5,"name":"shot.png"}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let fixture = tempfile::TempDir::new().expect("tempdir for the fixture");
    let path = fixture.path().join("shot.png");
    std::fs::write(&path, "the artifact bytes").expect("write fixture");

    let out = run_skill(
        "gitea/post_attachment.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &[path.to_str().expect("utf-8 path"), "--name", "shot.png"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted shot.png to acme/widgets#7"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/issues/7/assets", "the artifact bytes"),
        "the upload carried the file bytes in a multipart body"
    );
    let upload = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/issues/7/assets"))
        .expect("the upload request was captured");
    assert!(
        upload.body.contains(r#"name="attachment""#),
        "the file rides Gitea's `attachment` field: {}",
        upload.body
    );
    assert!(
        upload.target.contains("name="),
        "the display name rides the `?name=` query param: {}",
        upload.target
    );
}

/// `post_comment.py --issue 9` posts to the OVERRIDE issue, not the env-resolved
/// `GITEA_PR_NUMBER=7` — pinning the `--issue` > env precedence.
#[test]
fn gitea_post_comment_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues/9/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/post_comment.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &["looks good", "--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/issues/9/comments"),
        "the comment targeted the --issue override"
    );
    assert!(
        !forge.saw("POST", "/issues/7/comments"),
        "the env number was not used when --issue overrides it"
    );
}

/// `list_comments.py --issue 9` reads the OVERRIDE issue, not the env-resolved
/// `GITEA_PR_NUMBER=7`.
#[test]
fn gitea_list_comments_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v1/repos/acme/widgets/issues/9/comments",
            r#"[{"user":{"login":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/list_comments.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_PR_NUMBER", "7"),
        ],
        &["--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("GET", "/issues/9/comments"),
        "the thread read targeted the --issue override"
    );
    assert!(
        !forge.saw("GET", "/issues/7/comments"),
        "the env number was not used when --issue overrides it"
    );
}

/// `ask.py` posts the question and then writes its park marker **into scratch** —
/// the file the gitea trigger probes to reclassify the run's fault into a park.
/// The cwd is deliberately a *different* directory from scratch, and is asserted to
/// stay clean: the marker was cwd-relative once, which made the gate silently fail
/// under `in_worktree` (the cwd is a copy, torn down before the trigger reads it).
#[test]
fn gitea_ask_posts_the_question_and_writes_the_park_marker_in_scratch() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues/7/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let cwd = tempfile::TempDir::new().expect("tempdir for the cwd");

    let out = run_skill_in(
        "gitea/ask.py",
        Some(cwd.path()),
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_ISSUE_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch.path().to_str().expect("utf-8")),
        ],
        &["why?"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("POST", "/issues/7/comments", "why?"),
        "the question was posted to the issue"
    );
    assert!(
        scratch.path().join("park").is_file(),
        "the park marker landed in scratch, where the trigger reads it"
    );
    assert!(
        !cwd.path().join(".afkd").exists(),
        // ADR-0019's project-relative namespace, which does not move with afkd's own
        // directories — this asserts the *cwd* stayed clean, not afkd's home.
        "nothing was written relative to the cwd (a worktree copy would swallow it)"
    );
}

/// `ask.py` without `AFKD_SCRATCH_DIR` fails **before** posting: it has nowhere to
/// write the park marker, and a posted question that nothing can park would leave
/// the issue claimed with a question on it forever. The dual of the "post first,
/// mark second" ordering.
#[test]
fn gitea_ask_without_scratch_dir_fails_before_posting() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v1/repos/acme/widgets/issues/7/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitea/ask.py",
        bin.path(),
        &[
            ("GITEA_BASE_URL", forge.base_url()),
            ("GITEA_TOKEN", "PAT"),
            ("GITEA_REPO", "acme/widgets"),
            ("GITEA_ISSUE_NUMBER", "7"),
        ],
        &["why?"],
    );

    assert_ne!(out.status.code(), Some(0), "a missing scratch dir fails");
    assert!(
        stderr_of(&out).contains("AFKD_SCRATCH_DIR"),
        "the error names the missing variable; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/comments"),
        "the question was never posted, so no issue is left asking with no park"
    );
}

// --- github write-back -------------------------------------------------------

/// `fetch_attachment.py` scans the active issue/PR's **body** and its **comments**
/// for GitHub's two embedded-image URL shapes (`user-images.githubusercontent.com`
/// in the body, `user-attachments/assets/<uuid>` in a comment) and downloads each
/// from the matched URL's own host with the `Authorization: Bearer` header —
/// asserted by both files landing under `attachments/` with the served bytes, the
/// download's token header (the private-repo path), and the token never echoed.
#[test]
fn github_fetch_attachment_downloads_body_and_comment_images() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7",
            r#"{"body":"see {{BASE}}/user-images.githubusercontent.com/42/shot.png"}"#,
        )
        .get(
            "/api/v3/repos/acme/widgets/issues/7/comments",
            r#"[{"body":"and {{BASE}}/user-attachments/assets/11111111-1111-1111-1111-111111111111 too"}]"#,
        )
        .get("/user-images.githubusercontent.com/42/shot.png", "shot bytes")
        .get(
            "/user-attachments/assets/11111111-1111-1111-1111-111111111111",
            "uuid bytes",
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "ghtoken-secret"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    // Each printed line is a written path; both land under attachments/ with the
    // served bytes (the uuid shape's extension is header-derived — `.bin` here,
    // since the loopback always answers application/json — so read by path).
    let written: Vec<String> = stdout
        .lines()
        .filter(|l| l.contains("/attachments/"))
        .map(|l| std::fs::read_to_string(l).expect("a written path is readable"))
        .collect();
    assert!(
        written.iter().any(|c| c == "shot bytes") && written.iter().any(|c| c == "uuid bytes"),
        "both the body image and the comment image were downloaded; stdout=\n{stdout}"
    );
    // The renderable-basename half: the user-images shape keeps its `.png`.
    assert!(
        stdout.lines().any(|l| l.ends_with("shot.png")),
        "the user-images download keeps a renderable name; stdout=\n{stdout}"
    );
    assert!(
        forge.saw_header("GET", "/user-images", "Authorization", "Bearer"),
        "the download carries the token (so private-repo images succeed)"
    );
    assert!(
        !stdout.contains("ghtoken-secret") && !stderr_of(&out).contains("ghtoken-secret"),
        "the token value is never echoed; stdout=\n{stdout}\nstderr=\n{}",
        stderr_of(&out)
    );
}

/// The same URL referenced twice downloads once, and two distinct URLs that share
/// a basename land at two distinct paths (the hashed `<token>` namespace) — neither
/// clobbers the other. Asserted by a single download GET for the repeated URL and
/// two coexisting files.
#[test]
fn github_fetch_attachment_dedups_and_namespaces() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7",
            r#"{"body":"{{BASE}}/user-images.githubusercontent.com/42/shot.png then {{BASE}}/user-images.githubusercontent.com/42/shot.png again and {{BASE}}/user-images.githubusercontent.com/99/shot.png"}"#,
        )
        .get("/api/v3/repos/acme/widgets/issues/7/comments", "[]")
        .get(
            "/user-images.githubusercontent.com/42/shot.png",
            "first bytes",
        )
        .get(
            "/user-images.githubusercontent.com/99/shot.png",
            "second bytes",
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let repeated = forge
        .captured()
        .into_iter()
        .filter(|c| {
            c.method == "GET" && c.path() == "/user-images.githubusercontent.com/42/shot.png"
        })
        .count();
    assert_eq!(repeated, 1, "the repeated URL is downloaded exactly once");

    let stdout = stdout_of(&out);
    let paths: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("/attachments/"))
        .collect();
    assert_eq!(
        paths.len(),
        2,
        "two distinct URLs write two files; stdout=\n{stdout}"
    );
    // The same basename under two distinct hashed namespaces — distinct parents.
    let parent = |p: &str| Path::new(p).parent().expect("a parent dir").to_path_buf();
    assert_ne!(
        parent(paths[0]),
        parent(paths[1]),
        "distinct URLs land under distinct hashed namespaces (no clobber)"
    );
    let mut contents: Vec<String> = paths
        .iter()
        .map(|p| std::fs::read_to_string(p).expect("a written path is readable"))
        .collect();
    contents.sort();
    assert_eq!(
        contents,
        vec!["first bytes".to_string(), "second bytes".to_string()],
        "both distinct URLs' bytes coexist on disk"
    );
}

/// A crafted `…/user-attachments/assets/<uuid>/../../etc/passwd` cannot escape:
/// the `<basename>` is basenamed (`passwd`) and the `<token>` namespace has no
/// separator, so the write stays under `attachments/` and nothing lands at
/// `scratch/etc/passwd`.
#[test]
fn github_fetch_attachment_is_traversal_safe() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7",
            r#"{"body":"crafted {{BASE}}/user-attachments/assets/11111111-1111-1111-1111-111111111111/../../etc/passwd"}"#,
        )
        .get("/api/v3/repos/acme/widgets/issues/7/comments", "[]")
        .get(
            "/user-attachments/assets/11111111-1111-1111-1111-111111111111/../../etc/passwd",
            "trav bytes",
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        !scratch.path().join("etc").exists(),
        "the crafted `../../etc` component never becomes a real path"
    );
    let stdout = stdout_of(&out);
    let printed = stdout
        .lines()
        .find(|l| l.contains("/attachments/"))
        .expect("the write is reported");
    let written = std::fs::canonicalize(printed).expect("the written path resolves");
    let attachments = std::fs::canonicalize(scratch.path().join("attachments"))
        .expect("the attachments dir exists");
    assert!(
        written.starts_with(&attachments),
        "the write stays under attachments/: {}",
        written.display()
    );
    assert!(
        printed.ends_with("passwd.bin"),
        "the crafted path is basenamed to `passwd`; stdout=\n{stdout}"
    );
}

/// An issue/PR whose body and comments carry only a plain, non-matching link is a
/// clean success: `no attachments on …` on stdout, exit 0, and no `attachments/`
/// dir — the recognition does not over-match an ordinary URL.
#[test]
fn github_fetch_attachment_empty_is_success() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7",
            r#"{"body":"see https://example.com/page for details"}"#,
        )
        .get(
            "/api/v3/repos/acme/widgets/issues/7/comments",
            r#"[{"body":"nothing embedded here"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("no attachments on acme/widgets#7"),
        "the empty case is a clean success line; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !scratch.path().join("attachments").exists(),
        "no attachments dir is created when nothing matches"
    );
}

/// Both failure reads exit non-zero with no token leak: a non-2xx on the issue
/// read, and a non-2xx on a matched image's download.
#[test]
fn github_fetch_attachment_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    // (a) The issue read itself fails.
    let read_fail = Loopback::builder()
        .route("GET", "/api/v3/repos/acme/widgets/issues/7", 500, "{}")
        .start();
    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", read_fail.base_url()),
            ("GITHUB_TOKEN", "supersecret"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "a 500 on the issue read must fail"
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stderr=\n{}",
        stderr_of(&out)
    );

    // (b) The reads succeed but a matched image's download is non-2xx.
    let download_fail = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7",
            r#"{"body":"{{BASE}}/user-images.githubusercontent.com/42/shot.png"}"#,
        )
        .get("/api/v3/repos/acme/widgets/issues/7/comments", "[]")
        .route(
            "GET",
            "/user-images.githubusercontent.com/42/shot.png",
            404,
            "nope",
        )
        .start();
    let out = run_skill(
        "github/fetch_attachment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", download_fail.base_url()),
            ("GITHUB_TOKEN", "supersecret"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "a 404 on the download must fail the run"
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stderr=\n{}",
        stderr_of(&out)
    );
}

/// `list_comments.py --issue 9` reads the OVERRIDE issue, not the env-resolved
/// `GITHUB_PR_NUMBER=7`.
#[test]
fn github_list_comments_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/9/comments",
            r#"[{"user":{"login":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "github/list_comments.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
        ],
        &["--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("GET", "/issues/9/comments"),
        "the thread read targeted the --issue override"
    );
    assert!(
        !forge.saw("GET", "/issues/7/comments"),
        "the env number was not used when --issue overrides it"
    );
}

/// `post_comment.py --issue 9` posts to the OVERRIDE issue, not the env-resolved
/// `GITHUB_PR_NUMBER=7`.
#[test]
fn github_post_comment_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v3/repos/acme/widgets/issues/9/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "github/post_comment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
        ],
        &["looks good", "--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/issues/9/comments"),
        "the comment targeted the --issue override"
    );
    assert!(
        !forge.saw("POST", "/issues/7/comments"),
        "the env number was not used when --issue overrides it"
    );
}

/// `post_comment.py` POSTs the comment to the GHES issue/PR comments endpoint on
/// the env-resolved number (`GITHUB_PR_NUMBER=7`, no `--issue`) and reports it —
/// asserted by the request the loopback received (the comment body) plus the
/// skill's stdout marker.
#[test]
fn github_post_comment_posts_the_comment_to_the_forge() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v3/repos/acme/widgets/issues/7/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "github/post_comment.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
        ],
        &["looks good"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted a comment to acme/widgets#7"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/issues/7/comments", "looks good"),
        "the forge received the comment body"
    );
}

/// `list_comments.py` GETs the env-resolved thread and renders each comment
/// (github reads `user.login`) — asserted by the comment body appearing on stdout
/// and the read request the loopback received.
#[test]
fn github_list_comments_prints_the_thread() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v3/repos/acme/widgets/issues/7/comments",
            r#"[{"user":{"login":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "github/list_comments.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_PR_NUMBER", "7"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("ship it"),
        "the rendered thread carries the comment body; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw("GET", "/issues/7/comments"),
        "the forge was read for the thread"
    );
}

/// `open_pr.py` resolves the branch and pushes (both via a stub `git`), then POSTs
/// the pull request against the GHES `/pulls` endpoint — asserted by the create
/// request carrying the title and the `Closes #N` issue link the skill embeds. The
/// push is neutralised by the stub; its real git-smart-HTTP half is flagged future
/// work in the matrix.
#[test]
fn github_open_pr_opens_a_pull_request() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v3/repos/acme/widgets/pulls", r#"{"number":9}"#)
        .start();
    let bin = bin_with_stub_git();

    let out = run_skill(
        "github/open_pr.py",
        bin.path(),
        &[
            ("GITHUB_HOST", forge.base_url()),
            ("GITHUB_TOKEN", "PAT"),
            ("GITHUB_REPO", "acme/widgets"),
            ("GITHUB_ISSUE_NUMBER", "7"),
        ],
        &["Fix the bug"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("opened a pull request for acme/widgets (feature-branch → main)"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/pulls", "Fix the bug"),
        "the PR was opened with the title"
    );
    assert!(
        forge.saw_body("POST", "/pulls", "Closes #7"),
        "the PR body links back to the originating issue"
    );
}

// --- gitlab write-back -------------------------------------------------------

/// `fetch_attachment.py` scans the active MR's **description** and its **notes**
/// for `/uploads/<hash>/<file>` references and downloads each through the REST
/// uploads endpoint with the `PRIVATE-TOKEN` header — asserted by both files
/// landing under `attachments/<hash>/` (same basename, distinct hash → distinct
/// path) with the served bytes and the download's token header.
#[test]
fn gitlab_fetch_attachment_downloads_into_scratch() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let hash_a = "a".repeat(32);
    let hash_b = "b".repeat(32);
    let desc = format!("{{\"description\":\"see /uploads/{hash_a}/image.png in the body\"}}");
    let notes = format!("[{{\"body\":\"and /uploads/{hash_b}/image.png in a note\"}}]");
    let upload_a = format!("/api/v4/projects/42/uploads/{hash_a}/image.png");
    let upload_b = format!("/api/v4/projects/42/uploads/{hash_b}/image.png");
    let forge = Loopback::builder()
        .get("/api/v4/projects/42/merge_requests/7", &desc)
        .get("/api/v4/projects/42/merge_requests/7/notes", &notes)
        .get(&upload_a, "alpha bytes")
        .get(&upload_b, "beta bytes")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "gitlab/fetch_attachment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "glpat-secret"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_MR_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    // The same basename under two distinct hashes lands at two distinct paths —
    // neither clobbers the other (the `<hash>` namespacing).
    let dest_a = scratch
        .path()
        .join("attachments")
        .join(&hash_a)
        .join("image.png");
    let dest_b = scratch
        .path()
        .join("attachments")
        .join(&hash_b)
        .join("image.png");
    assert_eq!(
        std::fs::read_to_string(&dest_a).expect("the description's upload was written"),
        "alpha bytes"
    );
    assert_eq!(
        std::fs::read_to_string(&dest_b).expect("the note's upload was written"),
        "beta bytes"
    );
    assert!(
        stdout_of(&out).contains(&format!("attachments/{hash_a}/image.png"))
            && stdout_of(&out).contains(&format!("attachments/{hash_b}/image.png")),
        "both written paths are reported; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_header("GET", "/uploads", "PRIVATE-TOKEN", "glpat-secret"),
        "the download authenticates with the token header (so private files succeed)"
    );
}

/// A crafted `/uploads/../../x/file` and a non-hex `/uploads/notahash/evil.sh`
/// simply do not match the `[0-9a-f]{32}` hash pin — nothing is downloaded and no
/// `/uploads` GET is issued, and a reference-free issue is a clean success.
#[test]
fn gitlab_fetch_attachment_ignores_non_hash_reference() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let desc = "{\"description\":\"try /uploads/notahash/evil.sh and /uploads/../../x/pwn\"}";
    let forge = Loopback::builder()
        .get("/api/v4/projects/42/issues/7", desc)
        .get("/api/v4/projects/42/issues/7/notes", "[]")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "gitlab/fetch_attachment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("no attachments on 42#7"),
        "a reference-free issue is a clean success line; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !scratch.path().join("attachments").exists(),
        "no non-conforming reference is ever used as a directory component"
    );
    assert!(
        !forge.saw("GET", "/uploads"),
        "the hash pin rejects the crafted/non-hex references before any download"
    );
}

/// `post_attachment.py` uploads the file bytes verbatim in GitLab's `file` field to
/// `/uploads`, then posts a note embedding the returned `markdown` — asserted by
/// the captured upload body, its field name and token header, and the note body.
#[test]
fn gitlab_post_attachment_uploads_file_field_and_posts_note() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let hash_c = "c".repeat(32);
    let upload_resp = format!("{{\"markdown\":\"![shot.png](/uploads/{hash_c}/shot.png)\"}}");
    let forge = Loopback::builder()
        .post("/api/v4/projects/42/uploads", &upload_resp)
        .post("/api/v4/projects/42/merge_requests/7/notes", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let fixture = tempfile::TempDir::new().expect("tempdir for the fixture");
    let path = fixture.path().join("shot.png");
    std::fs::write(&path, "the artifact bytes").expect("write fixture");

    let out = run_skill(
        "gitlab/post_attachment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "glpat-secret"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_MR_NUMBER", "7"),
        ],
        &[path.to_str().expect("utf-8 path")],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted shot.png to 42#7"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/uploads", "the artifact bytes"),
        "the upload carried the file bytes verbatim in a multipart body"
    );
    let upload = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/uploads"))
        .expect("the upload request was captured");
    assert!(
        upload.body.contains(r#"name="file""#),
        "the file rides GitLab's `file` field: {}",
        upload.body
    );
    assert!(
        forge.saw_header("POST", "/uploads", "PRIVATE-TOKEN", "glpat-secret"),
        "the upload authenticates with the token header, never a query param"
    );
    assert!(
        forge.saw_body(
            "POST",
            "/merge_requests/7/notes",
            &format!("/uploads/{hash_c}/shot.png")
        ),
        "the returned markdown embed is posted as a note"
    );
}

/// `post_comment.py --mr 9` on an active **issue** run retargets that MR's notes —
/// the cross-kind reference gitea's number-only flag could not express.
#[test]
fn gitlab_post_comment_honours_mr_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v4/projects/42/merge_requests/9/notes", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/post_comment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
        ],
        &["looks good", "--mr", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/merge_requests/9/notes"),
        "the note targeted the --mr override's MR"
    );
    assert!(
        !forge.saw("POST", "/issues/7/notes"),
        "the active issue was not used when --mr overrides it cross-kind"
    );
}

/// `list_comments.py --mr 9` on an active **issue** run reads that MR's notes.
#[test]
fn gitlab_list_comments_honours_mr_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v4/projects/42/merge_requests/9/notes",
            r#"[{"author":{"username":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/list_comments.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
        ],
        &["--mr", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("GET", "/merge_requests/9/notes"),
        "the thread read targeted the --mr override's MR"
    );
    assert!(
        !forge.saw("GET", "/issues/7/notes"),
        "the active issue was not used when --mr overrides it cross-kind"
    );
}

/// `post_comment.py --issue 9` on an active **MR** run retargets that issue's notes
/// — the cross-kind reference the other way.
#[test]
fn gitlab_post_comment_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v4/projects/42/issues/9/notes", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/post_comment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_MR_NUMBER", "7"),
        ],
        &["looks good", "--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/issues/9/notes"),
        "the note targeted the --issue override's issue"
    );
    assert!(
        !forge.saw("POST", "/merge_requests/7/notes"),
        "the active MR was not used when --issue overrides it cross-kind"
    );
}

/// `list_comments.py --issue 9` on an active **MR** run reads that issue's notes,
/// with `group/widgets` also exercising the `group%2Fwidgets` project encoding.
#[test]
fn gitlab_list_comments_honours_issue_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v4/projects/group%2Fwidgets/issues/9/notes",
            r#"[{"author":{"username":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/list_comments.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "group/widgets"),
            ("GITLAB_MR_NUMBER", "7"),
        ],
        &["--issue", "9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("GET", "/projects/group%2Fwidgets/issues/9/notes"),
        "the read hit the --issue override under the percent-encoded project path"
    );
    assert!(
        !forge.saw("GET", "/merge_requests/7/notes"),
        "the active MR was not used when --issue overrides it cross-kind"
    );
}

/// `post_comment.py --issue 9 --mr 10` together is an error (argparse's mutually
/// exclusive group) — a non-zero exit and no `/notes` POST reaches the forge.
#[test]
fn gitlab_post_comment_rejects_both_overrides() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/post_comment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
        ],
        &["looks good", "--issue", "9", "--mr", "10"],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "both overlays at once must fail"
    );
    assert!(
        !forge.saw("POST", "/notes"),
        "argparse rejects the conflicting flags before any network"
    );
}

/// `list_comments.py --issue 9 --mr 10` together is likewise an error.
#[test]
fn gitlab_list_comments_rejects_both_overrides() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/list_comments.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
        ],
        &["--issue", "9", "--mr", "10"],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "both overlays at once must fail"
    );
    assert!(
        !forge.saw("GET", "/notes"),
        "argparse rejects the conflicting flags before any network"
    );
}

/// `list_issues.py` prints one `#<iid>  <title>` line per open issue on the
/// project (`?state=opened`).
#[test]
fn gitlab_list_issues_lists_open_issues() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v4/projects/42/issues",
            r#"[{"iid":3,"title":"first bug"},{"iid":5,"title":"second bug"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/list_issues.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("#3  first bug") && stdout.contains("#5  second bug"),
        "both open issues are listed; stdout=\n{stdout}"
    );
    assert!(
        forge.saw("GET", "/projects/42/issues"),
        "the open-issues list was read"
    );
}

/// `post_comment.py` POSTs the note to the env-resolved MR's notes endpoint
/// (`GITLAB_MR_NUMBER=7`, no `--mr`) and reports it — asserted by the request the
/// loopback received (the note body) plus the skill's stdout marker.
#[test]
fn gitlab_post_comment_posts_the_note_to_the_forge() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v4/projects/42/merge_requests/7/notes", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/post_comment.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_MR_NUMBER", "7"),
        ],
        &["looks good"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted a comment to 42#7"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/merge_requests/7/notes", "looks good"),
        "the forge received the note body"
    );
}

/// `list_comments.py` GETs the env-resolved MR thread and renders each note
/// (gitlab reads `author.username`) — asserted by the note body appearing on
/// stdout and the read request the loopback received.
#[test]
fn gitlab_list_comments_prints_the_notes() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/api/v4/projects/42/merge_requests/7/notes",
            r#"[{"author":{"username":"alice"},"updated_at":"2024-01-01T00:00:00Z","body":"ship it"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "gitlab/list_comments.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_MR_NUMBER", "7"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("ship it"),
        "the rendered thread carries the note body; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw("GET", "/merge_requests/7/notes"),
        "the forge was read for the thread"
    );
}

/// `open_mr.py` resolves the branch and pushes (both via a stub `git`), then POSTs
/// the merge request against the `/merge_requests` create endpoint — asserted by
/// the create request carrying the title and the `Closes #N` issue link the skill
/// embeds. The push is neutralised by the stub; its real git-smart-HTTP half is
/// flagged future work in the matrix.
#[test]
fn gitlab_open_mr_opens_a_merge_request() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/api/v4/projects/42/merge_requests", r#"{"iid":9}"#)
        .start();
    let bin = bin_with_stub_git();

    let out = run_skill(
        "gitlab/open_mr.py",
        bin.path(),
        &[
            ("GITLAB_BASE_URL", forge.base_url()),
            ("GITLAB_TOKEN", "PAT"),
            ("GITLAB_PROJECT", "42"),
            ("GITLAB_ISSUE_NUMBER", "7"),
        ],
        &["Fix the bug"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("opened the merge request for 42 (feature-branch → main)"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/merge_requests", "Fix the bug"),
        "the MR was opened with the title"
    );
    assert!(
        forge.saw_body("POST", "/merge_requests", "Closes #7"),
        "the MR description links back to the originating issue"
    );
}

// --- telegram write-back -----------------------------------------------------

/// `send_message.py` POSTs the message to the Bot API's `sendMessage` — asserted
/// by the urlencoded form body the loopback received plus the stdout marker.
#[test]
fn telegram_send_message_posts_to_the_bot_api() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = Loopback::builder()
        .post("/botT/sendMessage", r#"{"ok":true}"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "telegram/send_message.py",
        bin.path(),
        &[
            ("TELEGRAM_API_BASE", bot.base_url()),
            ("TELEGRAM_BOT_TOKEN", "T"),
            ("TELEGRAM_CHAT_ID", "42"),
        ],
        &["done"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("sent a message to chat 42"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        bot.saw_body("POST", "/sendMessage", "text=done"),
        "the bot API received the urlencoded message"
    );
}

/// `send_file.py` POSTs the file to the Bot API's `sendDocument` — asserted by
/// the multipart body the loopback received (the file bytes) plus the stdout
/// marker. Proves the base-URL seam and multipart request shape end-to-end.
#[test]
fn telegram_send_file_posts_to_the_bot_api() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = Loopback::builder()
        .post("/botT/sendDocument", r#"{"ok":true}"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let fixture = tempfile::TempDir::new().expect("tempdir for the fixture");
    let path = fixture.path().join("report.txt");
    std::fs::write(&path, "the artifact bytes").expect("write fixture");

    let out = run_skill(
        "telegram/send_file.py",
        bin.path(),
        &[
            ("TELEGRAM_API_BASE", bot.base_url()),
            ("TELEGRAM_BOT_TOKEN", "T"),
            ("TELEGRAM_CHAT_ID", "42"),
        ],
        &[path.to_str().expect("utf-8 path")],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("sent report.txt to chat 42"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        bot.saw_body("POST", "/sendDocument", "the artifact bytes"),
        "the bot API received the file bytes in a multipart body"
    );
}

/// `list_messages.py` GETs `getUpdates` and renders each pending message —
/// asserted by the message text on stdout and the read request the bot received.
#[test]
fn telegram_list_messages_prints_pending_updates() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = Loopback::builder()
        .get(
            "/botT/getUpdates",
            r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":10,"date":1700000000,"chat":{"id":42,"type":"private"},"from":{"id":7,"first_name":"Human"},"text":"hi human"}}]}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "telegram/list_messages.py",
        bin.path(),
        &[
            ("TELEGRAM_API_BASE", bot.base_url()),
            ("TELEGRAM_BOT_TOKEN", "T"),
            // Pin the chat filter to the stubbed message's chat, so the render is
            // independent of any `TELEGRAM_CHAT_ID` inherited from the host env.
            ("TELEGRAM_CHAT_ID", "42"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("hi human"),
        "the rendered peek carries the message text; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        bot.saw("GET", "/getUpdates"),
        "the bot's pending updates were read"
    );
}

// --- trello write-back -------------------------------------------------------

/// `list_lists.py` GETs the board's lists and prints them — asserted by a list
/// name on stdout and the read request the loopback received. Proves the board
/// default (`$TRELLO_BOARD_ID`) and the base-URL seam.
#[test]
fn trello_list_lists_prints_the_board_lists() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/boards/BID/lists", r#"[{"id":"l1","name":"Todo"}]"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_lists.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_BOARD_ID", "BID"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("Todo"),
        "the rendered lists carry the list name; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(forge.saw("GET", "/lists"), "the board's lists were read");
}

/// `list_cards.py` GETs a list's cards from the REQUIRED positional list id — and
/// a second run with no list id fails on argparse before any network, pinning
/// "list id required, no env default".
#[test]
fn trello_list_cards_requires_a_list_id_and_reads_it() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/lists/l1/cards", r#"[{"id":"c9","name":"Bug"}]"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
    ];

    let out = run_skill("trello/list_cards.py", bin.path(), &env, &["l1"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("Bug"),
        "the rendered cards carry the card name; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(forge.saw("GET", "/lists/l1/cards"), "the list was read");

    // No positional list id: argparse fails (exit non-zero) before any network.
    let bare = run_skill("trello/list_cards.py", bin.path(), &env, &[]);
    assert_ne!(
        bare.status.code(),
        Some(0),
        "the list id is required, with no env default"
    );
}

/// `list_attachments.py` GETs the card's attachments and prints each — asserted by
/// the attachment id and name on stdout and the read request the loopback saw.
#[test]
fn trello_list_attachments_lists_card_attachments() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/1/cards/CARD/attachments",
            r#"[{"id":"att1","name":"bug.png","mimeType":"image/png","bytes":11}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_attachments.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("att1") && stdout.contains("bug.png"),
        "the listing carries the attachment id and name; stdout=\n{stdout}"
    );
    assert!(
        forge.saw("GET", "/attachments"),
        "the card's attachments were read"
    );
}

/// Asserted by: the file landing under `attachments/` with the bytes, the
/// `Authorization: OAuth …` header on the download, and the absence of
/// `key=`/`token=` on the download target.
#[test]
fn trello_fetch_attachment_downloads_with_the_oauth_header() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/1/cards/CARD/attachments/att1",
            r#"{"id":"att1","name":"bug.png","url":"{{BASE}}/download/bug.png","bytes":11}"#,
        )
        .get("/download/bug.png", "the image bytes")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let scratch_str = scratch.path().to_str().expect("utf-8 scratch");

    let out = run_skill(
        "trello/fetch_attachment.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
            ("AFKD_SCRATCH_DIR", scratch_str),
        ],
        &["att1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    // The written path is printed and the file holds the downloaded bytes.
    let dest = scratch.path().join("attachments").join("bug.png");
    assert!(
        stdout_of(&out).contains("attachments/bug.png"),
        "the written path is reported; stdout=\n{}",
        stdout_of(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&dest).expect("the attachment was written"),
        "the image bytes"
    );
    assert!(
        forge.saw_header("GET", "/download", "Authorization", "OAuth"),
        "the download authenticates with the OAuth header"
    );
    let download = forge
        .captured()
        .into_iter()
        .find(|c| c.path().contains("/download"))
        .expect("the download request was captured");
    assert!(
        !download.target.contains("key=") && !download.target.contains("token="),
        "the download target carries no query creds: {}",
        download.target
    );
}

#[test]
fn trello_post_attachment_uploads_multipart_with_query_creds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post(
            "/1/cards/CARD/attachments",
            r#"{"id":"att2","name":"fix.png"}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let fixture = tempfile::TempDir::new().expect("tempdir for the fixture");
    let path = fixture.path().join("fix.png");
    std::fs::write(&path, "the artifact bytes").expect("write fixture");

    let out = run_skill(
        "trello/post_attachment.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[path.to_str().expect("utf-8 path")],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("posted fix.png to card CARD"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw_body("POST", "/attachments", "the artifact bytes"),
        "the upload carried the file bytes in a multipart body"
    );
    let upload = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/attachments"))
        .expect("the upload request was captured");
    assert!(
        upload.target.contains("key=") && upload.target.contains("token="),
        "the upload authenticates with query creds (finding 1): {}",
        upload.target
    );
    assert!(
        !upload.body.contains("[afkd-note]"),
        "no afkd surface writes the afkd-note marker: {}",
        upload.body
    );
}

/// `post_attachment.py` rejects a file over the 10 MB cap BEFORE any network:
/// non-zero exit, the cap named on stderr, and no upload request at the forge.
#[test]
fn trello_post_attachment_rejects_oversized_file() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/1/cards/CARD/attachments", r#"{"id":"att2"}"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let fixture = tempfile::TempDir::new().expect("tempdir for the fixture");
    let path = fixture.path().join("big.bin");
    // One byte over the 10 MB pre-flight cap.
    std::fs::write(&path, vec![b'a'; 10 * 1024 * 1024 + 1]).expect("write oversized fixture");

    let out = run_skill(
        "trello/post_attachment.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[path.to_str().expect("utf-8 path")],
    );

    assert_ne!(
        out.status.code(),
        Some(0),
        "an oversized file must not be uploaded"
    );
    assert!(
        stderr_of(&out).contains("10 MB"),
        "the cap is named on stderr; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/attachments"),
        "the guard fires before any upload is attempted"
    );
}

/// `post_comment.py --card` posts to the OVERRIDE card, not `$TRELLO_CARD_ID` —
/// pinning the `--card` > env precedence and the env-only (no scratch) resolution.
#[test]
fn trello_post_comment_honours_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/1/cards/OTHER/actions/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/post_comment.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["looks good", "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/cards/OTHER/actions"),
        "the comment targeted the --card override"
    );
    assert!(
        !forge.saw("POST", "/cards/CARD/actions"),
        "the env card id was not used when --card overrides it"
    );
}

/// Decode an `application/x-www-form-urlencoded` value — `+` for a space, `%XX` for
/// everything else — so a test reads back the exact comment body a helper put on
/// the wire rather than an escaped approximation of it.
fn form_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                Ok(byte) => {
                    out.push(byte);
                    i += 3;
                }
                Err(_) => {
                    out.push(b'%');
                    i += 1;
                }
            },
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `ask.py` posts the question and then writes its park marker **into scratch** —
/// the file the trello trigger probes to reclassify the run's outcome into a park.
/// The cwd is deliberately a *different* directory from scratch, and is asserted to
/// stay clean: a cwd-relative marker silently fails the gate under `in_worktree`
/// (the cwd is a copy, torn down before the trigger reads it).
///
/// The question is the realistic shape — multi-paragraph, fenced, unicode, an `&`
/// and a `+` that a naive query builder would mangle — so this also pins that the
/// url-encoded query round-trips the body verbatim.
#[test]
fn trello_ask_posts_the_question_and_writes_the_park_marker_in_scratch() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/1/cards/CARD/actions/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");
    let cwd = tempfile::TempDir::new().expect("tempdir for the cwd");
    let question = "I can't build this — the card reads two ways:\n\n\
                    1. `pick_from` names the **list**, or\n2. it names the label 名前\n\n\
                    ```conf\ntrigger trello { pick_from \"Up for Grabs\" }\n```\n\n\
                    which did you mean? 🙏 (a + b & c)";

    let out = run_skill_in(
        "trello/ask.py",
        Some(cwd.path()),
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
            ("AFKD_SCRATCH_DIR", scratch.path().to_str().expect("utf-8")),
        ],
        &[question],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let posted = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/cards/CARD/actions"))
        .expect("the question was posted to the card");
    let text = posted
        .target
        .split_once("text=")
        .and_then(|(_, rest)| rest.split('&').next())
        .map(form_decode)
        .expect("the comment text rides the query string");
    assert_eq!(text, question, "the whole question survives url-encoding");
    assert!(
        !posted.target.contains("<REPLACE"),
        "no placeholder reached the board: {}",
        posted.target
    );
    assert!(
        scratch.path().join("park").is_file(),
        "the park marker landed in scratch, where the trigger reads it"
    );
    assert!(
        !cwd.path().join("park").exists(),
        "nothing was written relative to the cwd (a worktree copy would swallow it)"
    );
}

/// `ask.py` without `AFKD_SCRATCH_DIR` fails **before** posting: it has nowhere to
/// write the park marker, and a posted question that nothing can park would leave
/// the card claimed with a question on it and then fail the run outright. The dual
/// of the "post first, mark second" ordering.
#[test]
fn trello_ask_without_scratch_dir_fails_before_posting() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/1/cards/CARD/actions/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/ask.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["which of the two did you mean?"],
    );

    assert_ne!(out.status.code(), Some(0), "a missing scratch dir fails");
    assert!(
        stderr_of(&out).contains("AFKD_SCRATCH_DIR"),
        "the error names the missing variable; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/actions/comments"),
        "the question was never posted, so no card is left asking with no park"
    );
}

/// A non-2xx post leaves **no** marker: the run then fails normally rather than
/// parking a card that has no question on it — the other half of the ordering.
#[test]
fn trello_ask_leaves_no_marker_when_the_post_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("POST", "/1/cards/CARD/actions/comments", 401, "invalid key")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");

    let out = run_skill(
        "trello/ask.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
            ("AFKD_SCRATCH_DIR", scratch.path().to_str().expect("utf-8")),
        ],
        &["which of the two did you mean?"],
    );

    assert_ne!(out.status.code(), Some(0), "a refused post fails");
    assert!(forge.saw("POST", "/actions/comments"), "it did try");
    assert!(
        !scratch.path().join("park").exists(),
        "no marker: a card with no question on it must never be parked"
    );
    assert!(
        !stderr_of(&out).contains("supersecret") && !stdout_of(&out).contains("supersecret"),
        "the token is never echoed; stderr=\n{}",
        stderr_of(&out)
    );
}

/// `ask.py --card` asks on the OVERRIDE card, not `$TRELLO_CARD_ID` — the same
/// `--card` > env precedence its sibling helpers carry.
#[test]
fn trello_ask_honours_the_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post("/1/cards/OTHER/actions/comments", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for scratch");

    let out = run_skill(
        "trello/ask.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
            ("AFKD_SCRATCH_DIR", scratch.path().to_str().expect("utf-8")),
        ],
        &["which of the two did you mean?", "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(forge.saw("POST", "/cards/OTHER/actions"));
    assert!(
        !forge.saw("POST", "/cards/CARD/actions"),
        "the env card id was not used when --card overrides it"
    );
}

/// `create_card.py` POSTs the card's fields as a **JSON body**, with only the creds
/// in the query string — the shape that keeps a multi-kilobyte `desc` off the
/// request line (Trello's edge 414s a query that long). Asserted by each field in
/// the captured body, an *exact* query string ("and nothing else"), the created
/// card's short url on stdout, and the token appearing in neither stream.
#[test]
fn trello_create_card_posts_a_json_body_with_query_creds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post(
            "/1/cards",
            r#"{"id":"c1","name":"Title","shortUrl":"https://trello.com/c/ab12"}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/create_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
        ],
        &["L1", "Title", "--desc", "Body"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    for field in [
        r#""idList": "L1""#,
        r#""name": "Title""#,
        r#""desc": "Body""#,
        // `--pos` was not passed: the default rides the body too.
        r#""pos": "bottom""#,
    ] {
        assert!(
            forge.saw_body("POST", "/1/cards", field),
            "{field} travels in the JSON body; captured=\n{:?}",
            forge.captured()
        );
    }
    let captured = forge.captured();
    let [create] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    assert_eq!(
        create.target, "/1/cards?key=k&token=supersecret",
        "the query carries the creds and nothing else"
    );
    assert!(
        stdout_of(&out).contains("https://trello.com/c/ab12"),
        "the created card's short url is reported; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// A ~10 KB `--desc-file` body posts successfully and arrives INTACT — the
/// regression lock on the HTTP 414. The 414 itself lives in Trello's edge and the
/// loopback would serve a 10 KB query string happily, so what is locked is the
/// shape that avoids it: the description in the body (asserted on a marker at its
/// *tail*, so a truncated transfer fails) and provably not on the request line.
#[test]
fn trello_create_card_large_desc_file_rides_the_body() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post(
            "/1/cards",
            r#"{"id":"c1","shortUrl":"https://trello.com/c/ab12"}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for the desc file");
    let body_file = scratch.path().join("body.md");
    std::fs::write(
        &body_file,
        format!("{}END-OF-DESC-MARKER", "x".repeat(10_000)),
    )
    .expect("write the desc fixture");

    let out = run_skill(
        "trello/create_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
        ],
        &[
            "L1",
            "Big",
            "--desc-file",
            body_file.to_str().expect("utf-8 desc path"),
        ],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("POST", "/1/cards", "END-OF-DESC-MARKER"),
        "the description's tail arrived, so the whole body did"
    );
    let captured = forge.captured();
    let [create] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    assert!(
        !create.target.contains("desc") && create.target.len() < 128,
        "the description stays off the request line; target={}",
        create.target
    );
}

/// Both positionals are required, with no env default: a bare run and a run with
/// only the list id each fail on argparse before any network — mirroring
/// `trello_list_cards_requires_a_list_id_and_reads_it`.
#[test]
fn trello_create_card_requires_a_list_id_and_a_title() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().post("/1/cards", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
    ];

    let bare = run_skill("trello/create_card.py", bin.path(), &env, &[]);
    assert_ne!(
        bare.status.code(),
        Some(0),
        "the list id and title are required, with no env default"
    );

    let titleless = run_skill("trello/create_card.py", bin.path(), &env, &["L1"]);
    assert_ne!(
        titleless.status.code(),
        Some(0),
        "a list id alone is not enough: the title is required too"
    );

    assert!(
        forge.captured().is_empty(),
        "neither run issued a request; captured=\n{:?}",
        forge.captured()
    );
}

/// The description's two sources are mutually exclusive, and an unreadable
/// `--desc-file` fails cleanly: both guards precede the network.
#[test]
fn trello_create_card_rejects_conflicting_or_unreadable_desc_sources() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().post("/1/cards", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
    ];

    let both = run_skill(
        "trello/create_card.py",
        bin.path(),
        &env,
        &["L1", "Title", "--desc", "x", "--desc-file", "/tmp/body.md"],
    );
    assert_ne!(
        both.status.code(),
        Some(0),
        "a description cannot come from two sources at once"
    );

    let unreadable = run_skill(
        "trello/create_card.py",
        bin.path(),
        &env,
        &["L1", "Title", "--desc-file", "/nonexistent/dir/body.md"],
    );
    assert_ne!(
        unreadable.status.code(),
        Some(0),
        "an unreadable --desc-file fails the run"
    );

    assert!(
        forge.captured().is_empty(),
        "both guards fire before any card is created; captured=\n{:?}",
        forge.captured()
    );
}

/// A non-2xx from the board exits non-zero, prints no success line, and never
/// echoes the token (mirrors `trello_check_item_non_2xx_fails`).
#[test]
fn trello_create_card_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("POST", "/1/cards", 400, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/create_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
        ],
        &["L1", "Title"],
    );

    assert_ne!(out.status.code(), Some(0), "a 400 must fail the create");
    assert!(
        !stdout_of(&out).contains("created card"),
        "no success line on a failed create; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// The SKILL.md placeholder title is refused with exit 2 and no request, the way
/// `post_comment.py` refuses its placeholder. The string below is copied from
/// SKILL.md, so a doc/code drift fails here.
#[test]
fn trello_create_card_refuses_the_placeholder_title() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().post("/1/cards", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/create_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
        ],
        &["L1", "<REPLACE WITH YOUR CARD TITLE>"],
    );

    assert_eq!(
        out.status.code(),
        Some(2),
        "the placeholder title is refused; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        forge.captured().is_empty(),
        "the placeholder never reaches the board; captured=\n{:?}",
        forge.captured()
    );
}

/// `--pos top` is honoured and rides the body — the override of the `bottom`
/// default asserted by `trello_create_card_posts_a_json_body_with_query_creds`.
#[test]
fn trello_create_card_pos_top_rides_the_body() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .post(
            "/1/cards",
            r#"{"id":"c1","shortUrl":"https://trello.com/c/ab12"}"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/create_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
        ],
        &["L1", "Urgent", "--pos", "top"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("POST", "/1/cards", r#""pos": "top""#),
        "the --pos override travels in the JSON body; captured=\n{:?}",
        forge.captured()
    );
}

/// `set_description.py` PUTs the new `desc` as a **JSON body**, with only the creds
/// in the query string — the shape that keeps a multi-kilobyte description off the
/// request line (Trello's edge 414s a query that long), mirroring create_card.py.
/// Asserted by the desc in the captured body, an *exact* query string, and the
/// token appearing in neither the body's query nor either stream.
#[test]
fn trello_set_description_puts_a_json_body_with_query_creds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_description.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--desc", "the new body"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", r#""desc""#),
        "the desc field travels in the JSON body; captured=\n{:?}",
        forge.captured()
    );
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", "the new body"),
        "the new description text travels in the body; captured=\n{:?}",
        forge.captured()
    );
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    assert_eq!(
        put.target, "/1/cards/CARD?key=k&token=supersecret",
        "the query carries the creds and nothing else (no desc on the request line)"
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// A ~10 KB `--desc-file` body PUTs successfully and arrives INTACT — the same
/// regression lock on the HTTP 414 that `trello_create_card_large_desc_file_rides_the_body`
/// holds for create: the description in the body (asserted on a marker at its tail,
/// so a truncated transfer fails) and provably not on the request line.
#[test]
fn trello_set_description_large_desc_file_rides_the_body() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let scratch = tempfile::TempDir::new().expect("tempdir for the desc file");
    let body_file = scratch.path().join("desc.md");
    std::fs::write(
        &body_file,
        format!("{}END-OF-DESC-MARKER", "x".repeat(10_000)),
    )
    .expect("write the desc fixture");

    let out = run_skill(
        "trello/set_description.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--desc-file", body_file.to_str().expect("utf-8 desc path")],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", "END-OF-DESC-MARKER"),
        "the description's tail arrived, so the whole body did"
    );
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    assert!(
        !put.target.contains("desc") && put.target.len() < 128,
        "the description stays off the request line; target={}",
        put.target
    );
}

/// `read_description.py` GETs the card's `desc` field and prints it verbatim —
/// asserted by the description text on stdout and the read request the loopback saw.
#[test]
fn trello_read_description_prints_the_desc() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"desc":"the current body"}"#)
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/read_description.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("the current body"),
        "the current desc is printed; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw("GET", "/1/cards/CARD"),
        "the read targeted the card; captured=\n{:?}",
        forge.captured()
    );
}

/// Both description helpers honour `--card`, addressing the override rather than
/// `$TRELLO_CARD_ID` — the account-wide-token blast radius the other helpers carry.
#[test]
fn trello_set_description_honours_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/OTHER", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_description.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--desc", "override body", "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("PUT", "/1/cards/OTHER"),
        "the update targeted the --card override"
    );
    assert!(
        !forge.saw("PUT", "/1/cards/CARD"),
        "the env card id was not used when --card overrides it"
    );
}

/// `set_description.py` requires exactly one description source: neither (argparse's
/// required group) and both at once each fail before any network, mirroring
/// `create_card.py`'s mutually-exclusive `--desc`/`--desc-file`.
#[test]
fn trello_set_description_rejects_missing_or_conflicting_desc_sources() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
        ("TRELLO_CARD_ID", "CARD"),
    ];

    let neither = run_skill("trello/set_description.py", bin.path(), &env, &[]);
    assert_ne!(
        neither.status.code(),
        Some(0),
        "a description source is required"
    );
    let both = run_skill(
        "trello/set_description.py",
        bin.path(),
        &env,
        &["--desc", "a", "--desc-file", "/tmp/x"],
    );
    assert_ne!(
        both.status.code(),
        Some(0),
        "--desc and --desc-file are mutually exclusive"
    );
    assert!(
        forge.captured().is_empty(),
        "neither run reached the network; captured=\n{:?}",
        forge.captured()
    );
}

/// A house-style card title as the grooming agent actually writes them: a
/// conventional-commit prefix, a wide emoji, an em dash, and the `&`/`?`/quote
/// characters a query string would have to escape — the fixture both `set_name.py`
/// body assertions read, so the "one shape per endpoint" claim is tested against
/// the input that would break the other shape.
const HOUSE_STYLE_TITLE: &str =
    "feat(tui): the 🕸️ note names the operation — \"restart to adopt\" & not the key?";

/// `set_name.py` PUTs the new `name` as a **JSON body**, with only the creds in the
/// query string — the one-shape-per-endpoint rule its header documents, mirroring
/// `set_description.py`. Asserted by decoding the captured body and comparing the
/// title byte-for-byte (so the emoji/em-dash escaping round-trips), an *exact* query
/// string, and the token appearing in neither stream.
#[test]
fn trello_set_name_puts_a_json_body_with_query_creds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[HOUSE_STYLE_TITLE],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    let payload: serde_json::Value = serde_json::from_str(&put.body).expect("the PUT body is JSON");
    assert_eq!(
        payload["name"], HOUSE_STYLE_TITLE,
        "the title arrives intact — emoji, em dash, quotes and all; body={}",
        put.body
    );
    assert_eq!(
        put.target, "/1/cards/CARD?key=k&token=supersecret",
        "the query carries the creds and nothing else (no name on the request line)"
    );
    assert!(
        stdout_of(&out).contains("renamed card CARD"),
        "the rename is reported; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// A multi-kilobyte title PUTs successfully and arrives INTACT — the same HTTP 414
/// regression lock `trello_set_description_large_desc_file_rides_the_body` holds for
/// the description: the title in the body (asserted on a marker at its tail, so a
/// truncated transfer fails) and provably not on the request line.
#[test]
fn trello_set_name_long_title_rides_the_body() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let title = format!(
        "{HOUSE_STYLE_TITLE} {}END-OF-TITLE-MARKER",
        "x".repeat(8_000)
    );

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[&title],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", "END-OF-TITLE-MARKER"),
        "the title's tail arrived, so the whole body did"
    );
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("exactly one request was issued; captured=\n{captured:?}");
    };
    assert!(
        !put.target.contains("name") && put.target.len() < 128,
        "the title stays off the request line; target={}",
        put.target
    );
}

/// `set_name.py` honours `--card`, addressing the override rather than
/// `$TRELLO_CARD_ID` — the account-wide-token blast radius the other helpers carry.
#[test]
fn trello_set_name_honours_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/OTHER", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[HOUSE_STYLE_TITLE, "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("PUT", "/1/cards/OTHER"),
        "the rename targeted the --card override"
    );
    assert!(
        !forge.saw("PUT", "/1/cards/CARD"),
        "the env card id was not used when --card overrides it"
    );
}

/// The SKILL.md placeholder title is refused with exit 2 and no request, the way
/// `create_card.py` refuses its own. The string below is copied from SKILL.md, so a
/// doc/code drift fails here.
#[test]
fn trello_set_name_refuses_the_placeholder_title() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["<REPLACE WITH YOUR NEW TITLE>"],
    );

    assert_eq!(
        out.status.code(),
        Some(2),
        "the placeholder title is refused; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        forge.captured().is_empty(),
        "the placeholder never reaches the board; captured=\n{:?}",
        forge.captured()
    );
}

/// The title is a required positional: no args fails (argparse, exit 2) before any
/// network — the argparse-rejection case of the description template.
#[test]
fn trello_set_name_requires_a_title() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_ne!(out.status.code(), Some(0), "a title is required");
    assert!(
        forge.captured().is_empty(),
        "the missing title never reaches the network; captured=\n{:?}",
        forge.captured()
    );
}

/// A non-2xx from the board exits non-zero, prints no success line, and never
/// echoes the token (mirrors `trello_create_card_non_2xx_fails`).
#[test]
fn trello_set_name_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("PUT", "/1/cards/CARD", 401, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/set_name.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[HOUSE_STYLE_TITLE],
    );

    assert_ne!(out.status.code(), Some(0), "a 401 must fail the rename");
    assert!(
        stderr_of(&out).contains("CARD"),
        "the error names the card; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("renamed card"),
        "no success line on a failed rename; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `move_card.py <LIST-ID>` PUTs `idList` (plus the `top` default `pos`) as a JSON
/// body with only the creds in the query — the same one-shape-per-endpoint rule
/// `set_name.py` follows. A positional id needs no board read, so the move is
/// *exactly one* request.
#[test]
fn trello_move_card_by_list_id_puts_idlist() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/move_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L9"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("a list id needs no board read, so exactly one request; captured=\n{captured:?}");
    };
    assert!(
        put.body.contains(r#""idList": "L9""#) && put.body.contains(r#""pos": "top""#),
        "the target list and the `top` default travel in the JSON body; body={}",
        put.body
    );
    assert_eq!(
        put.target, "/1/cards/CARD?key=k&token=supersecret",
        "the query carries the creds and nothing else (no idList on the request line)"
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `move_card.py --name Backlog` reads the card's own `idBoard`, resolves the name
/// against that board's lists, and PUTs the resolved id. The board fixture is
/// adversarial: a `Backlog (old)` decoy the target is a prefix of, and a wide
/// CJK/emoji list name — so a prefix, substring, or case-folded match resolves the
/// wrong list and reds here.
#[test]
fn trello_move_card_by_name_resolves_and_moves() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID"}"#)
        .get(
            "/1/boards/BID/lists",
            r#"[{"id":"L1","name":"Backlog (old)"},
                {"id":"L2","name":"📋 バックログ"},
                {"id":"L9","name":"Backlog"},
                {"id":"L3","name":"backlog"}]"#,
        )
        .put("/1/cards/CARD", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/move_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
            // The board a --name resolves against comes from the CARD, never from
            // this: a wrong board here must not reach the wire.
            ("TRELLO_BOARD_ID", "WRONG-BOARD"),
        ],
        &["--name", "Backlog"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("GET", "/1/boards/BID/lists") && !forge.saw("GET", "/1/boards/WRONG-BOARD"),
        "the name resolved against the card's own board; captured=\n{:?}",
        forge.captured()
    );
    let put = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "PUT")
        .expect("the PUT request was captured");
    let payload: serde_json::Value = serde_json::from_str(&put.body).expect("the PUT body is JSON");
    assert_eq!(
        payload["idList"], "L9",
        "--name Backlog resolved to the exact match, not a prefix or a case fold; body={}",
        put.body
    );
}

/// `--pos bottom` is honoured and rides the body — the override of the `top` default
/// asserted by `trello_move_card_by_list_id_puts_idlist`.
#[test]
fn trello_move_card_pos_bottom_rides_the_body() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/move_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L9", "--pos", "bottom"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", r#""pos": "bottom""#),
        "the --pos override travels in the JSON body; captured=\n{:?}",
        forge.captured()
    );
}

/// A `--name` that matches no list on the board, and one that matches two (Trello
/// permits duplicate list names), each error non-zero and move nothing.
#[test]
fn trello_move_card_unknown_and_ambiguous_names_fail() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID"}"#)
        .get(
            "/1/boards/BID/lists",
            r#"[{"id":"L1","name":"Doing"},
                {"id":"L2","name":"Doing"},
                {"id":"L9","name":"Backlog"}]"#,
        )
        .put("/1/cards/CARD", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
        ("TRELLO_CARD_ID", "CARD"),
    ];

    let unknown = run_skill(
        "trello/move_card.py",
        bin.path(),
        &env,
        &["--name", "ghost"],
    );
    assert_ne!(unknown.status.code(), Some(0), "an unknown name must fail");
    assert!(
        stderr_of(&unknown).contains("ghost"),
        "the error names the unknown list; stderr=\n{}",
        stderr_of(&unknown)
    );

    let ambiguous = run_skill(
        "trello/move_card.py",
        bin.path(),
        &env,
        &["--name", "Doing"],
    );
    assert_ne!(
        ambiguous.status.code(),
        Some(0),
        "a name matching two lists must fail rather than guess"
    );
    assert!(
        stderr_of(&ambiguous).contains("ambiguous"),
        "the error says why; stderr=\n{}",
        stderr_of(&ambiguous)
    );
    assert!(
        !forge.saw("PUT", "/1/cards/CARD"),
        "an unresolved name issues no move; captured=\n{:?}",
        forge.captured()
    );
}

/// `move_card.py` honours `--card`, and takes exactly one target selector: neither
/// a list id nor `--name`, or both at once, fails with exit 2 before any network.
#[test]
fn trello_move_card_honours_card_override_and_requires_one_target() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/OTHER", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let env = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
        ("TRELLO_CARD_ID", "CARD"),
    ];

    let out = run_skill(
        "trello/move_card.py",
        bin.path(),
        &env,
        &["L9", "--card", "OTHER"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("PUT", "/1/cards/OTHER"),
        "the move targeted the --card override"
    );
    assert!(
        !forge.saw("PUT", "/1/cards/CARD"),
        "the env card id was not used when --card overrides it"
    );

    let neither = run_skill("trello/move_card.py", bin.path(), &env, &[]);
    assert_eq!(
        neither.status.code(),
        Some(2),
        "a target list is required; stderr=\n{}",
        stderr_of(&neither)
    );
    let both = run_skill(
        "trello/move_card.py",
        bin.path(),
        &env,
        &["L9", "--name", "Backlog"],
    );
    assert_eq!(
        both.status.code(),
        Some(2),
        "a list id and --name are mutually exclusive; stderr=\n{}",
        stderr_of(&both)
    );
    assert_eq!(
        forge.captured().len(),
        1,
        "only the override run reached the network; captured=\n{:?}",
        forge.captured()
    );
}

/// A non-2xx on the move exits non-zero, prints no success line, and never echoes
/// the token (mirrors `trello_set_name_non_2xx_fails`).
#[test]
fn trello_move_card_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("PUT", "/1/cards/CARD", 400, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/move_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L9"],
    );

    assert_ne!(out.status.code(), Some(0), "a 400 must fail the move");
    assert!(
        stderr_of(&out).contains("L9"),
        "the error names the target list; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("moved card"),
        "no success line on a failed move; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `archive_card.py` with no args PUTs `{"closed": true}` as a JSON body with only
/// the creds in the query — the same one-shape-per-endpoint rule `move_card.py`
/// follows. It never GETs the card first (idempotent, no pre-read), so the archive is
/// *exactly one* request, and it names the card on stdout without echoing the token.
#[test]
fn trello_archive_card_puts_closed_true() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let captured = forge.captured();
    let [put] = &captured[..] else {
        panic!("archive is idempotent with no pre-read, so exactly one request; captured=\n{captured:?}");
    };
    assert!(
        put.body.contains(r#""closed": true"#),
        "the closed flag travels in the JSON body as a lowercase bool; body={}",
        put.body
    );
    assert_eq!(
        put.target, "/1/cards/CARD?key=k&token=supersecret",
        "the query carries the creds and nothing else (no closed on the request line)"
    );
    assert!(
        stdout_of(&out).contains("CARD"),
        "the confirmation names the card; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `archive_card.py --unarchive` PUTs `{"closed": false}` to the same endpoint — the
/// reverse verb (the `check_item.py --uncheck` precedent), pinning that the flag is a
/// real bool serialised to lowercase `false`, not the string `"true"`.
#[test]
fn trello_archive_card_unarchive_puts_closed_false() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/CARD", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--unarchive"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw_body("PUT", "/1/cards/CARD", r#""closed": false"#),
        "--unarchive rides `closed: false` in the JSON body; captured=\n{:?}",
        forge.captured()
    );
}

/// `archive_card.py` honours `--card`, and a missing card id or missing credentials
/// fails *before any request*, naming the unset variable — the AC with no move_card
/// analogue, proved by the loopback gaining no request across the failing runs.
#[test]
fn trello_archive_card_override_and_missing_env_fail() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder().put("/1/cards/OTHER", "{}").start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");
    let full = [
        ("TRELLO_API_BASE", forge.base_url()),
        ("TRELLO_API_KEY", "k"),
        ("TRELLO_TOKEN", "t"),
        ("TRELLO_CARD_ID", "CARD"),
    ];

    // (a) --card overrides the env card, and archives it and only it.
    let over = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &full,
        &["--card", "OTHER"],
    );
    assert_eq!(over.status.code(), Some(0), "stderr=\n{}", stderr_of(&over));
    assert!(
        forge.saw("PUT", "/1/cards/OTHER") && !forge.saw("PUT", "/1/cards/CARD"),
        "the archive targeted the --card override, not the env card; captured=\n{:?}",
        forge.captured()
    );

    // (b) no card id (empty stands for unset — `os.environ.get` returns "" and the
    //     guard's `not` treats it identically to None; the child inherits the ambient
    //     TRELLO_* of whatever run drives `cargo test`, so an unset var cannot be
    //     tested by omission, only by an empty override) → fails naming that var,
    //     before any request.
    let no_card = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", ""),
        ],
        &[],
    );
    assert_ne!(
        no_card.status.code(),
        Some(0),
        "a missing card id must fail"
    );
    assert!(
        stderr_of(&no_card).contains("TRELLO_CARD_ID"),
        "the error names the unset card variable; stderr=\n{}",
        stderr_of(&no_card)
    );

    // (c) a missing credential → fails naming that var, before any request.
    let no_token = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", ""),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );
    assert_ne!(no_token.status.code(), Some(0), "a missing token must fail");
    assert!(
        stderr_of(&no_token).contains("TRELLO_TOKEN"),
        "the error names the unset credential; stderr=\n{}",
        stderr_of(&no_token)
    );

    assert_eq!(
        forge.captured().len(),
        1,
        "only the --card override run reached the network; the guards run before any \
         request; captured=\n{:?}",
        forge.captured()
    );
}

/// A non-2xx on the archive exits non-zero, prints no success line, and never echoes
/// the token (mirrors `trello_move_card_non_2xx_fails`).
#[test]
fn trello_archive_card_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("PUT", "/1/cards/CARD", 400, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/archive_card.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_ne!(out.status.code(), Some(0), "a 400 must fail the archive");
    assert!(
        stderr_of(&out).contains("CARD"),
        "the error names the card; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("archived card"),
        "no success line on a failed archive; stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `list_checklists.py` GETs the card's checklists and prints each grouped — one
/// line per item carrying the checkItemId and its `[x]`/`[ ]` state — asserted by
/// both item ids and their states on stdout and the read request the loopback saw.
#[test]
fn trello_list_checklists_prints_items_with_ids_and_state() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get(
            "/1/cards/CARD/checklists",
            r#"[{"name":"Acceptance","checkItems":[
                {"id":"i1","name":"done thing","state":"complete"},
                {"id":"i2","name":"todo thing","state":"incomplete"}]},
                {"name":"Follow-up","checkItems":[
                {"id":"i3","name":"later","state":"incomplete"}]}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_checklists.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("i1  [x]") && stdout.contains("i2  [ ]") && stdout.contains("i3  [ ]"),
        "each item is listed with its id and state; stdout=\n{stdout}"
    );
    assert!(
        forge.saw("GET", "/checklists"),
        "the card's checklists were read"
    );
}

/// A card with no checklists is success, not an error: `list_checklists.py` prints
/// a single `no checklists on …` line and exits 0.
#[test]
fn trello_list_checklists_empty_is_success() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD/checklists", "[]")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_checklists.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("no checklists on card CARD"),
        "the empty case is a clean success line; stdout=\n{}",
        stdout_of(&out)
    );
}

/// `check_item.py ITEM` PUTs `state=complete` to the item's checkItem endpoint —
/// asserted by the request the loopback received (path + the state query param)
/// and the skill's stdout marker.
#[test]
fn trello_check_item_puts_state_complete() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .put("/1/cards/CARD/checkItem/ITEM", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/check_item.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["ITEM"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("marked ITEM complete on card CARD"),
        "stdout=\n{}",
        stdout_of(&out)
    );
    assert!(
        forge.saw("PUT", "/checkItem/ITEM"),
        "the item's state was set via a PUT to its checkItem endpoint"
    );
    let put = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "PUT" && c.path().contains("/checkItem/ITEM"))
        .expect("the PUT request was captured");
    assert!(
        put.target.contains("state=complete"),
        "the PUT carries state=complete: {}",
        put.target
    );
}

/// `check_item.py ITEM --uncheck` PUTs `state=incomplete` instead — asserted by
/// the state query param on the captured request.
#[test]
fn trello_check_item_uncheck_puts_state_incomplete() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .put("/1/cards/CARD/checkItem/ITEM", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/check_item.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["ITEM", "--uncheck"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let put = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "PUT" && c.path().contains("/checkItem/ITEM"))
        .expect("the PUT request was captured");
    assert!(
        put.target.contains("state=incomplete"),
        "--uncheck sends state=incomplete: {}",
        put.target
    );
}

/// `check_item.py ITEM --card OTHER` targets the OVERRIDE card's checkItem, not
/// `$TRELLO_CARD_ID` — pinning the `--card` > env precedence.
#[test]
fn trello_check_item_honours_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .put("/1/cards/OTHER/checkItem/ITEM", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/check_item.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["ITEM", "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("PUT", "/cards/OTHER/checkItem/ITEM"),
        "the tick targeted the --card override"
    );
    assert!(
        !forge.saw("PUT", "/cards/CARD/checkItem"),
        "the env card id was not used when --card overrides it"
    );
}

/// A bad id / API failure exits non-zero: a non-2xx on the PUT surfaces as a
/// failed run (and the token value is never echoed).
#[test]
fn trello_check_item_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .route("PUT", "/1/cards/CARD/checkItem/BAD", 400, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/check_item.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["BAD"],
    );

    assert_ne!(out.status.code(), Some(0), "a 400 must fail the tick");
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}

/// `list_labels.py` resolves the board from the card, GETs the board's labels, and
/// prints each `id  color  name` line — flagging the ones on the active card with
/// `[on card]`. Asserted by both GETs the loopback saw and the marked/unmarked
/// lines on stdout.
#[test]
fn trello_list_labels_lists_board_labels_and_flags_card_ones() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":["L1"]}"#)
        .get(
            "/1/boards/BID/labels",
            r#"[{"id":"L1","name":"ready","color":"green"},
                {"id":"L2","name":"blocked","color":"red"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_labels.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("L1  green  ready  [on card]"),
        "the on-card label is printed with id/color/name and flagged; stdout=\n{stdout}"
    );
    assert!(
        stdout.contains("L2  red  blocked") && !stdout.contains("L2  red  blocked  [on card]"),
        "the off-card label is printed but not flagged; stdout=\n{stdout}"
    );
    assert!(
        forge.saw("GET", "/cards/CARD") && forge.saw("GET", "/boards/BID/labels"),
        "the card and the board's labels were both read"
    );
}

/// A board with no labels is success, not an error: `list_labels.py` prints a
/// single `no labels defined on …` line and exits 0.
#[test]
fn trello_list_labels_empty_is_success() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .get("/1/boards/BID/labels", "[]")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/list_labels.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        stdout_of(&out).contains("no labels defined on board BID"),
        "the empty case is a clean success line; stdout=\n{}",
        stdout_of(&out)
    );
}

/// `add_label.py L1` POSTs the id to the card's idLabels endpoint — asserted by the
/// POST the loopback saw and the `value=L1` query on the captured request (the
/// value rides the query, not the body, so it shows on `.target`, not `saw_body`).
#[test]
fn trello_add_label_by_id_posts_idlabels() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .post("/1/cards/CARD/idLabels", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/cards/CARD/idLabels"),
        "the label id was POSTed to the card's idLabels endpoint"
    );
    let post = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/cards/CARD/idLabels"))
        .expect("the POST request was captured");
    assert!(
        post.target.contains("value=L1"),
        "the POST carries value=L1: {}",
        post.target
    );
}

/// `add_label.py --name ready` resolves the name against the board's labels to
/// `L1`, then POSTs that id — asserted by the resolved `value=L1` on the POST.
#[test]
fn trello_add_label_by_name_resolves_and_posts() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .get(
            "/1/boards/BID/labels",
            r#"[{"id":"L1","name":"ready","color":"green"}]"#,
        )
        .post("/1/cards/CARD/idLabels", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--name", "ready"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    let post = forge
        .captured()
        .into_iter()
        .find(|c| c.method == "POST" && c.path().contains("/cards/CARD/idLabels"))
        .expect("the POST request was captured");
    assert!(
        post.target.contains("value=L1"),
        "--name ready resolved to L1: {}",
        post.target
    );
}

/// A `--name` that matches no board label errors non-zero with a clear message and
/// issues no mutation.
#[test]
fn trello_add_label_unknown_name_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .get(
            "/1/boards/BID/labels",
            r#"[{"id":"L1","name":"ready","color":"green"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--name", "ghost"],
    );

    assert_ne!(out.status.code(), Some(0), "an unknown name must fail");
    assert!(
        stderr_of(&out).contains("ghost"),
        "the error names the unknown label; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/cards/CARD/idLabels"),
        "an unresolved name issues no mutation"
    );
}

/// A `--name` that matches more than one board label errors non-zero as ambiguous
/// and issues no mutation.
#[test]
fn trello_add_label_ambiguous_name_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .get(
            "/1/boards/BID/labels",
            r#"[{"id":"L1","name":"ready","color":"green"},
                {"id":"L2","name":"ready","color":"red"}]"#,
        )
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--name", "ready"],
    );

    assert_ne!(out.status.code(), Some(0), "an ambiguous name must fail");
    assert!(
        stderr_of(&out).contains("ambiguous"),
        "the error calls out the ambiguity; stderr=\n{}",
        stderr_of(&out)
    );
    assert!(
        !forge.saw("POST", "/cards/CARD/idLabels"),
        "an ambiguous name issues no mutation"
    );
}

/// Adding a label the card already carries is a no-op success — exit 0 with no
/// POST, so it never duplicates.
#[test]
fn trello_add_label_already_present_is_noop() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":["L1"]}"#)
        .post("/1/cards/CARD/idLabels", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        !forge.saw("POST", "/cards/CARD/idLabels"),
        "an already-present label is not re-POSTed"
    );
}

/// `remove_label.py L1` DELETEs the label from the card's idLabels endpoint —
/// asserted by the DELETE (id in the path) the loopback saw.
#[test]
fn trello_remove_label_by_id_deletes() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":["L1"]}"#)
        .delete("/1/cards/CARD/idLabels/L1", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/remove_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("DELETE", "/cards/CARD/idLabels/L1"),
        "the label was DELETEd from the card's idLabels endpoint"
    );
}

/// `remove_label.py --name ready` resolves the name to `L1`, then DELETEs it.
#[test]
fn trello_remove_label_by_name_resolves_and_deletes() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":["L1"]}"#)
        .get(
            "/1/boards/BID/labels",
            r#"[{"id":"L1","name":"ready","color":"green"}]"#,
        )
        .delete("/1/cards/CARD/idLabels/L1", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/remove_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["--name", "ready"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("DELETE", "/cards/CARD/idLabels/L1"),
        "--name ready resolved to L1 and was DELETEd"
    );
}

/// Removing a label the card does not carry is a no-op success — exit 0 with no
/// DELETE.
#[test]
fn trello_remove_label_absent_is_noop() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .delete("/1/cards/CARD/idLabels/L1", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/remove_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        !forge.saw("DELETE", "/cards/CARD/idLabels"),
        "an absent label is not DELETEd"
    );
}

/// `add_label.py L1 --card OTHER` reads and POSTs against the OVERRIDE card, not
/// `$TRELLO_CARD_ID` — pinning the `--card` > env precedence for the trio.
#[test]
fn trello_add_label_honours_card_override() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/OTHER", r#"{"idBoard":"BID","idLabels":[]}"#)
        .post("/1/cards/OTHER/idLabels", "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "t"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1", "--card", "OTHER"],
    );

    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", stderr_of(&out));
    assert!(
        forge.saw("POST", "/cards/OTHER/idLabels"),
        "the add targeted the --card override"
    );
    assert!(
        !forge.saw("GET", "/cards/CARD") && !forge.saw("POST", "/cards/CARD/idLabels"),
        "the env card id was not touched when --card overrides it"
    );
}

/// A non-2xx on the mutating call exits non-zero (and never echoes the token) — the
/// "real API failure" path shared by add/remove, pinned on `add_label.py`'s POST.
#[test]
fn trello_add_label_non_2xx_fails() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let forge = Loopback::builder()
        .get("/1/cards/CARD", r#"{"idBoard":"BID","idLabels":[]}"#)
        .route("POST", "/1/cards/CARD/idLabels", 400, "{}")
        .start();
    let bin = tempfile::TempDir::new().expect("tempdir for PATH");

    let out = run_skill(
        "trello/add_label.py",
        bin.path(),
        &[
            ("TRELLO_API_BASE", forge.base_url()),
            ("TRELLO_API_KEY", "k"),
            ("TRELLO_TOKEN", "supersecret"),
            ("TRELLO_CARD_ID", "CARD"),
        ],
        &["L1"],
    );

    assert_ne!(out.status.code(), Some(0), "a 400 must fail the add");
    assert!(
        !stdout_of(&out).contains("supersecret") && !stderr_of(&out).contains("supersecret"),
        "the token value is never echoed; stdout=\n{}\nstderr=\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
}
