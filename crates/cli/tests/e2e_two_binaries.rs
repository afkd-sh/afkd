//! End-to-end **the two binaries**: `afk` takes every command a person types and `afkd` is the
//! daemon alone, each driven as the real process.
//!
//! The rest of the suite sends each verb through `afk` and each bare-run daemon through `afkd`;
//! this file holds what each binary says about the other: `afkd`'s help screen lists none of
//! `afk`'s commands and points to `afk --help`, a bare `afk` prints its help, and `afk` given a
//! config as a script names `afkd`.

use std::collections::BTreeSet;
use std::path::Path;

use crate::common::*;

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
