//! End-to-end **bundled-skill** tests: the repo's stdlib-only Python skill
//! (`skills/telegram/<action>.py`) driven against the `common::loopback` bot stub, with
//! the skill's documented base-URL override (`TELEGRAM_API_BASE`) pointed at
//! `127.0.0.1:PORT`. This is the strongest **hermetic** seam for the skill layer: every
//! runtime worker provider spawns a real vendor binary (matrix `interp-seam`), so a
//! full trigger→agent→skill drive through the binary is not reachable without a live
//! agent; instead each helper is invoked directly the way it documents for tests, and
//! its observable behaviour — exit code, a stdout marker, and the request the stub
//! actually received — is asserted. The pipeline-reaches-the-skill half is
//! `e2e_pipeline.rs`'s, over a stub agent.
//!
//! Every test **gates on `python3`** (skips loudly via [`python3_available`], the
//! `git_available` idiom), so a python-less CI image stays green rather than
//! failing. The interpreter is invoked by **absolute path** ([`python3_path`]) so
//! the child's `PATH` is controlled independently of the one python runs under. No
//! `wait_or_kill`: a skill is a short one-shot, not a supervised daemon, so we read
//! the loopback capture directly after it exits (race-free — the stub writes its
//! response before the process returns).

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::loopback::Loopback;
use common::*;

/// Run a skill script (`skills/<rel>`) by absolute-path python3, with `PATH`
/// pointed at `bin` (a controlled dir), `env` wired, and `args` passed through.
/// Returns the collected output.
///
/// `AFKD_SCRATCH_DIR` is cleared before `env` is applied: a skill's view of scratch
/// must come from the test, not from the ambient environment. `cargo test` may
/// itself run as a step of an afkd run, which exports the variable into every
/// child — so a test would otherwise silently be a test of whatever run is driving
/// it.
fn run_skill(rel: &str, bin: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(python3_path());
    cmd.arg(skill_path(rel))
        .args(args)
        .env("PATH", bin)
        .env_remove("AFKD_SCRATCH_DIR");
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
