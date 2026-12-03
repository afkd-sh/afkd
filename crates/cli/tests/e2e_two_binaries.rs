//! End-to-end **the two binaries**: `afk` takes every command a person types and `afkd` is the
//! daemon alone, each driven as the real process.
//!
//! The rest of the suite sends each verb through `afk` and each bare-run daemon through `afkd`;
//! this file is the one that says why. It runs one case per way the split can be wrong: a verb
//! that stopped working through `afk`, a command `afkd` still answers to, a help screen that
//! names the other binary's commands, and the two version lines drifting apart.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / rendered wait, as `e2e_control.rs` has.
const BUDGET: Duration = Duration::from_secs(10);

/// The service the daemon case supervises, **qualified** as the daemon knows it.
const SVC: &str = "lunchbox.develop";

/// The `lunchbox` package: `develop` runs every 100ms and touches the sentinel [`DONE`], so the
/// file's appearance proves the daemon supervised its config and ran the service.
fn develop() -> String {
    format!(
        r#"import "afkd"; import "svc:interval"
develop :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    $ touch {DONE}
  }}
}}
"#
    )
}

/// Runs `afk args…` in `dir` to completion: `(exit code, stdout, stderr)`.
fn afk(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    split(&run_subcommand_args(dir, args))
}

/// Runs `afkd args…` in `dir` to completion: `(exit code, stdout, stderr)`.
fn afkd(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    split(&run_daemon_args(dir, args))
}

/// An [`Output`](std::process::Output) as its exit code and its two streams as text.
fn split(out: &std::process::Output) -> (Option<i32>, String, String) {
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The words a help screen's `COMMANDS` section lists: the first word of each row.
fn command_words(help: &str) -> BTreeSet<String> {
    help.split("\nCOMMANDS\n")
        .nth(1)
        .and_then(|section| section.split("\nOPTIONS\n").next())
        .expect("the help screen has a COMMANDS section")
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// Whether `text` holds `spelling` as a whole word, so `afkd start` is not found in "afkd starts".
fn names_whole(text: &str, spelling: &str) -> bool {
    text.match_indices(spelling).any(|(at, _)| {
        !text[at + spelling.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
    })
}

#[test]
fn afk_validates_a_config() {
    let dir = dir_with_config(NEUTRAL);
    let (code, out, err) = afk(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains(": valid"), "{out}{err}");
}

#[test]
fn afk_fmt_check_passes_a_formatted_file_and_lists_an_unformatted_one() {
    let dir = dir_with_config(NEUTRAL);
    let unformatted = "A :: 1 // one\nBB :: 2    // two\n";
    let formatted = afkd_lang::format(unformatted, afkd_app::agents()).expect("the file formats");
    assert_ne!(formatted, unformatted, "the fixture must need formatting");
    std::fs::write(dir.path().join("good.afk"), &formatted).expect("write the formatted file");
    std::fs::write(dir.path().join("bad.afk"), unformatted).expect("write the unformatted file");

    let (code, out, err) = afk(dir.path(), &["fmt", "--check", "good.afk"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, "", "a formatted file lists nothing: {out}");

    let (code, out, err) = afk(dir.path(), &["fmt", "--check", "bad.afk"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        out.contains("bad.afk"),
        "the unformatted file is listed: {out}{err}"
    );
}

#[test]
fn afk_installs_a_plugin_and_lists_it() {
    let dir = dir_with_config(NEUTRAL);
    let source = dir.path().join("notes");
    std::fs::create_dir_all(&source).expect("mk the plugin dir");
    std::fs::write(source.join("afkd-plugin.toml"), conf_pack_manifest()).expect("write manifest");
    for (name, body) in CONF_PACK_FILES {
        std::fs::write(source.join(name), body).expect("write a pack file");
    }

    let (code, out, err) = afk(dir.path(), &["install", "./notes"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Installed @local/notes"), "{out}{err}");

    let (code, out, err) = afk(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@local/notes"), "{out}{err}");
}

#[test]
fn a_bare_afkd_supervises_and_afk_reaches_it() {
    let dir = dir_with_tree("", &[("lunchbox", &develop())]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    // The daemon supervises its config: the service ran and left its sentinel.
    assert!(
        wait_for(&dir.path().join(DONE), BUDGET),
        "the supervised service never ran: no {DONE}"
    );

    let (code, out, err) = afk(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("develop"),
        "status names the service: {out}{err}"
    );

    // `afk top` attaches under a terminal and detaches on `q`, leaving the daemon be.
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |screen| screen.contains("Service")),
        "the board never painted; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "`afk top` detaches with exit 0"
    );

    let (code, out, err) = afk(dir.path(), &["stop", SVC]);
    assert_eq!(code, Some(0), "{out}{err}");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "the daemon drains on SIGINT");
}

#[test]
fn afkds_help_lists_none_of_afks_commands_and_points_to_afk() {
    let dir = dir_with_config(NEUTRAL);
    let (code, afk_help, err) = afk(dir.path(), &["--help"]);
    assert_eq!(code, Some(0), "{afk_help}{err}");
    let (code, help, err) = afkd(dir.path(), &["--help"]);
    assert_eq!(code, Some(0), "{help}{err}");

    let afks = command_words(&afk_help);
    assert!(
        afks.len() >= 6,
        "the scrape of afk's commands is empty: {afks:?}"
    );
    let daemons = command_words(&help);
    assert!(!daemons.is_empty(), "afkd's help lists its helpers");
    assert_eq!(
        daemons.intersection(&afks).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "afkd's COMMANDS list a command of afk's"
    );
    for word in &afks {
        for spelling in [format!("afk {word}"), format!("afkd {word}")] {
            assert!(
                !names_whole(&help, &spelling),
                "afkd's help shows `{spelling}`, a command that is afk's:\n{help}"
            );
        }
    }
    assert!(
        help.trim_end()
            .lines()
            .last()
            .is_some_and(|line| line.contains("afk --help")),
        "afkd's help ends by pointing to `afk --help`:\n{help}"
    );
}

#[test]
fn afkd_refuses_an_afk_command_and_names_it() {
    let dir = dir_with_config(NEUTRAL);
    let (code, out, err) = afkd(dir.path(), &["validate"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(
        err.contains("afk validate"),
        "the refusal hints at afk: {err}"
    );
}

#[test]
fn both_binaries_print_the_same_version() {
    let dir = dir_with_config(NEUTRAL);
    let (code, client, err) = afk(dir.path(), &["--version"]);
    assert_eq!(code, Some(0), "{client}{err}");
    let (code, daemon, err) = afkd(dir.path(), &["--version"]);
    assert_eq!(code, Some(0), "{daemon}{err}");
    assert!(!client.trim().is_empty(), "a version line is printed");
    assert_eq!(client, daemon);
}

#[test]
fn a_bare_afk_prints_its_help() {
    let dir = dir_with_config(NEUTRAL);
    let (code, out, err) = afk(dir.path(), &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("\nCOMMANDS\n"),
        "the help is on stdout: {out}{err}"
    );
}

#[test]
fn afk_refuses_a_config_it_cannot_run_as_a_script_and_names_afkd() {
    let dir = dir_with_config(NEUTRAL);
    std::fs::write(dir.path().join("daemon.afk"), NEUTRAL).expect("write the config");
    let (code, out, err) = afk(dir.path(), &["daemon.afk"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(
        err.contains("afkd daemon.afk"),
        "the refusal hints at afkd: {err}"
    );
}
