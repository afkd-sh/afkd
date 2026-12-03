//! End-to-end: what the real binary does when its stdout cannot be written. A pipe whose reader
//! has gone, as `afk runs | head` leaves it once `head` has its lines, ends what a command
//! prints and not the command: it runs to its end, exits with its own code and says nothing
//! about it. A stdout that fails another way, such as a full disk, is named on stderr and fails
//! the command. `afk runs` and `afk trace` are held to it in `e2e_runs.rs`, and
//! `self-uninstall` in `e2e_self_uninstall.rs`, beside the fixtures they need. A daemon keeps
//! its log's rule instead: what it prints on stdout is dropped when it cannot be written, and
//! its exit code is the same whatever its stdout and its `--log-format`.

use std::time::Duration;

use crate::common::*;

/// A file `fmt -` rewrites over several lines: a `;`-joined pair of settings it splits, wide
/// glyphs and an emoji in a string and a comment.
const UNFORMATTED: &str = "import \"svc:manual\"\n\n// 夜間ビルド — the nightly 🚀\nbuild :: service(manual) { work_dir \"/srv/媒体 ✓\"; autostart false }\n";

/// What `fmt -` cannot parse, so it fails whatever happens to its stdout.
const UNPARSEABLE: &str = "build :: service(manual) {\n";

/// Runs `afk <args>` from `home` with `stdin` on its stdin and a closed pipe as its stdout,
/// and returns its exit code and stderr.
fn on_a_closed_stdout(home: &std::path::Path, args: &[&str], stdin: &str) -> (Option<i32>, String) {
    let out = run_with_stdout(home, args, stdin.as_bytes(), closed_stdout());
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_closed_stdout_ends_the_output_and_not_the_command() {
    let home = client_home();
    let readable = run_with_stdin(home.path(), &["fmt", "-"], UNFORMATTED.as_bytes());
    assert_eq!(readable.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&readable.stdout).lines().count() > 3,
        "fmt - prints several lines to a reader"
    );

    for (args, stdin) in [
        (&["--version"][..], ""),
        (&["fmt", "-"], UNFORMATTED),
        // Coloured on a terminal, so written through a writer of their own.
        (&["--help"], ""),
        (&["validate"], ""),
        (&["lint"], ""),
        // A line printed by a client verb, not by the binary's own renderer.
        (&["cloud"], ""),
    ] {
        let (code, err) = on_a_closed_stdout(home.path(), args, stdin);
        assert_eq!(code, Some(0), "afk {args:?} on a closed stdout:\n{err}");
        assert_eq!(err, "", "afk {args:?} says nothing about a closed stdout");
    }

    // The command's own failure stands: what fails is said on stderr, as with a reader.
    let (code, err) = on_a_closed_stdout(home.path(), &["fmt", "-"], UNPARSEABLE);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("<stdin>"), "{err}");
    assert!(!err.contains("stdout"), "{err}");
}

#[test]
fn a_stdout_that_cannot_be_written_fails_the_command_with_its_reason() {
    let home = client_home();
    for args in [&["--version"][..], &["--help"], &["validate"], &["lint"]] {
        let out = run_with_stdout(home.path(), args, b"", full_stdout());
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "afkd: cannot write to stdout: No space left on device (os error 28)\n",
            "afk {args:?} on a full stdout"
        );
        assert_eq!(out.status.code(), Some(1), "afk {args:?} on a full stdout");
    }
}

#[test]
fn a_daemon_on_a_full_stdout_drains_to_its_own_exit_code() {
    for args in [&[][..], &["--log-format", "json"]] {
        let home = client_home();
        let daemon = spawn_headless_with_stdout(home.path(), args, full_stdout());
        assert!(
            wait_for(&socket_path(home.path()), Duration::from_secs(10)),
            "the daemon given {args:?} never bound its control socket"
        );
        signal_child(&daemon, libc::SIGINT);
        let out = wait_or_kill(daemon, Duration::from_secs(10));
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "the daemon given {args:?} on a full stdout:\n{err}"
        );
        assert!(
            !err.contains("cannot write to stdout"),
            "the daemon given {args:?} on a full stdout:\n{err}"
        );
    }
}
