//! End-to-end **bundled-skill write-back** tests: the repo's stdlib-only Python
//! skills (`skills/<vendor>/<action>.py`) driven against the `common::loopback`
//! forge/bot stub, with the skill's documented base-URL override
//! (`GITEA_BASE_URL` / `TELEGRAM_API_BASE`) pointed at `127.0.0.1:PORT`. This is
//! the strongest **hermetic** seam for the skill layer: the only runtime worker
//! provider is `claude` (matrix `interp-seam`), so a full trigger→agent→skill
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
    let mut cmd = Command::new(python3_path());
    cmd.arg(skill_path(rel)).args(args).env("PATH", bin);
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
