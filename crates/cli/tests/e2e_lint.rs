//! End-to-end `afkd lint` tests: a line one character past the limit is one `line-length`
//! finding at column 101 and exit 1, in text and in JSON; a line of exactly 100 characters
//! passes, ASCII or two-byte `å`; a config `validate` refuses gets `validate`'s output byte
//! for byte and no rule runs; and a package file the entry imports is linted too.
//!
//! `lint` is a non-interactive read-only mode, so each case is a straight spawn-and-capture
//! (no PTY) over the default entry [`dir_with_config`] seeds. Every long line is built with
//! `repeat`, so this file keeps the margin it tests.

use std::path::Path;

use common::*;

mod common;

/// `afkd lint` over the seeded default config with `args` after it, returning
/// `(stdout, stderr, code)`.
fn lint(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let mut words = vec!["lint"];
    words.extend(args);
    let out = run_subcommand_args(dir, &words);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// [`NEUTRAL`] with `line` added as its last line, and the 1-based number `line` has there.
fn neutral_with(line: &str) -> (String, usize) {
    let config = format!("{NEUTRAL}{line}\n");
    (config, NEUTRAL.lines().count() + 1)
}

/// The verdict line `lint` prints for the seeded entry of `dir`.
fn verdict(dir: &Path, found: &str, files: &str) -> String {
    let root = daemon_afkd(dir);
    format!(
        "{} {}: {found} — 1 rule over {files}\n",
        glyph(found),
        root.display()
    )
}

fn glyph(found: &str) -> char {
    if found == "no findings" {
        '✓'
    } else {
        '✗'
    }
}

#[test]
fn a_line_of_101_characters_is_one_finding_at_column_101() {
    let long = format!("// {}", "x".repeat(98));
    let (config, at) = neutral_with(&long);
    let dir = dir_with_config(&config);

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "a finding exits 1: {stderr}");
    let message = "line is 101 characters long, over the limit of 100";
    assert_eq!(
        stderr,
        format!(
            "daemon.afkd:{at}:101: warning: line-length: {message}\n{long}\n{}^\n",
            " ".repeat(100)
        ),
        "one finding: the headline, the line and one caret under column 101"
    );
    assert_eq!(stdout, verdict(dir.path(), "1 finding", "1 file"));

    // The same finding as one §18.1 JSON object, the verdict unchanged.
    let (json_stdout, json_stderr, json_code) = lint(dir.path(), &["--log-format=json"]);
    assert_eq!(json_code, Some(1), "{json_stderr}");
    assert_eq!(
        json_stdout, stdout,
        "the verdict does not change under json"
    );
    let lines: Vec<&str> = json_stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line: {json_stderr}");
    let finding: serde_json::Value = serde_json::from_str(lines[0]).expect("a JSON object");
    assert_eq!(finding["file"], "daemon.afkd", "{finding}");
    assert_eq!(finding["line"], at, "{finding}");
    assert_eq!(finding["col"], 101, "{finding}");
    assert_eq!(finding["severity"], "warning", "{finding}");
    assert_eq!(
        finding["message"],
        format!("line-length: {message}"),
        "{finding}"
    );
    assert_eq!(finding["source"], long.as_str(), "{finding}");
}

#[test]
fn lines_of_exactly_100_characters_are_clean() {
    // ASCII, and two-byte `å`: 198 bytes, which a byte count would flag.
    for line in [
        format!("// {}", "x".repeat(97)),
        format!("//{}", "å".repeat(98)),
    ] {
        assert_eq!(line.chars().count(), 100, "{line}");
        let (config, _) = neutral_with(&line);
        let dir = dir_with_config(&config);
        let (stdout, stderr, code) = lint(dir.path(), &[]);
        assert_eq!(code, Some(0), "{line}: {stderr}");
        assert!(!stderr.contains("line-length"), "{line}: {stderr}");
        assert_eq!(
            stdout,
            verdict(dir.path(), "no findings", "1 file"),
            "{line}"
        );
    }
}

#[test]
fn a_config_validate_refuses_gets_its_card_and_no_rule_runs() {
    let long = format!("// {}", "x".repeat(117));
    let dir = dir_with_config(&format!(
        "import \"afkd\"; import \"service:interval\"\n\n{long}\n\
         broken :: service(interval) {{\n  every     1h\n  autostart mabye\n\n  \
         on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
    ));

    let linted = run_subcommand(dir.path(), "lint");
    let validated = run_subcommand(dir.path(), "validate");
    assert_eq!(linted.status.code(), Some(1), "an invalid config exits 1");
    assert_eq!(linted.stdout, validated.stdout, "the verdict is validate's");
    assert_eq!(linted.stderr, validated.stderr, "the card is validate's");
    let stdout = String::from_utf8_lossy(&linted.stdout);
    let stderr = String::from_utf8_lossy(&linted.stderr);
    assert!(stdout.contains(": invalid — 1 error"), "{stdout}");
    assert!(
        stderr.contains("mabye"),
        "the card names the fault: {stderr}"
    );
    assert!(
        !stdout.contains("line-length") && !stderr.contains("line-length"),
        "no rule ran: {stdout}{stderr}"
    );
}

#[test]
fn a_package_file_is_linted_too() {
    let long = format!("// {}", "å".repeat(120));
    let package = format!(
        "{long}\nnoop :: service(manual) {{\n  \
         on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
    );
    let dir = dir_with_tree("", &[("lun", &package)]);

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stderr}");
    let headlines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains(": warning: "))
        .collect();
    assert_eq!(
        headlines,
        vec![concat!(
            "lun/lun.afkd:3:101: warning: line-length: ",
            "line is 123 characters long, over the limit of 100"
        )],
        "the one finding is in the package file: {stderr}"
    );
    assert_eq!(stdout, verdict(dir.path(), "1 finding", "2 files"));
}
