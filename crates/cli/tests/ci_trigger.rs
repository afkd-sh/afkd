//! The CI trigger contract: **CI runs once per commit.**
//!
//! A push to `master` and a pull request each start a run, and a push to any other branch
//! starts none, since its pull request's own run already checks the commit. A bare `push`
//! trigger beside `pull_request` runs CI twice on every commit pushed to a pull request's
//! branch. The workspace reads no YAML, so the test reads `ci.yml` as text and pins its
//! `on:` block line for line.

use std::fs;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The trigger block `ci.yml` must hold: a push limited to `master`, and every pull request.
const TRIGGER: [&str; 4] = [
    "on:",
    "  push:",
    "    branches: [master]",
    "  pull_request:",
];

/// The CI file's trigger block: the line that starts with `on:`, then each line after it that
/// is indented and not blank. The block ends at the first blank or unindented line, which is
/// not part of it. A file with no `on:` line has an empty block.
fn trigger_block(workflow: &str) -> Vec<&str> {
    let mut lines = workflow.lines().skip_while(|l| !l.starts_with("on:"));
    let Some(on) = lines.next() else {
        return Vec::new();
    };
    std::iter::once(on)
        .chain(lines.take_while(|l| l.starts_with(' ') && !l.trim().is_empty()))
        .collect()
}

#[test]
fn ci_runs_on_master_pushes_and_pull_requests_only() {
    let workflow =
        fs::read_to_string(format!("{REPO_ROOT}/.github/workflows/ci.yml")).expect("read ci.yml");
    let block = trigger_block(&workflow);
    assert_eq!(
        block, TRIGGER,
        "ci.yml must run on a push to master and on pull requests only: a push to any other \
         branch would run CI a second time on a commit its pull request already runs; found \
         {block:#?}"
    );
}

#[test]
fn the_trigger_block_ends_at_the_first_blank_or_unindented_line() {
    let flow = "name: CI\n\non: [push, pull_request]\n\npermissions:\n  contents: read\n";
    assert_eq!(
        trigger_block(flow),
        ["on: [push, pull_request]"],
        "a one-line trigger is its own block"
    );
    let flow = "on:\n  push:\n    branches: [master]\n  pull_request:\n# Least privilege\njobs:\n";
    assert_eq!(
        trigger_block(flow),
        TRIGGER,
        "an unindented comment ends the block"
    );
    assert!(
        trigger_block("name: CI\njobs:\n").is_empty(),
        "a file with no trigger has an empty block"
    );
}
