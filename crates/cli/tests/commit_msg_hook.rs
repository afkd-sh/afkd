//! The commit-message contract: **`tools/commit-msg` refuses a message that is not
//! laid out the way the README's *Working on the code* says**, and lets through the
//! ones git writes itself while a branch is still being worked on.
//!
//! The hook is what keeps the rule from rotting: the pipeline's commit agent reads
//! the same paragraph, but a prompt only asks, so a subject with its body run on
//! after it reached `master` more than once before the hook stood in the way. Each
//! case runs the real script on a message file, as git runs it.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};

/// The hook, reached from this crate the way the `llms.txt` contract reaches the repo
/// root.
fn hook() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/commit-msg"
    ))
}

/// Runs the hook on `message`, written to a file of its own as git writes
/// `COMMIT_EDITMSG`.
fn check(message: &str) -> Output {
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    file.write_all(message.as_bytes()).expect("write message");
    Command::new(hook())
        .arg(file.path())
        .output()
        .expect("run tools/commit-msg")
}

fn assert_passes(message: &str) {
    let out = check(message);
    assert!(
        out.status.success(),
        "{message:?} was refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Asserts the hook refuses `message` and says `why` about it.
fn assert_refused(message: &str, why: &str) {
    let out = check(message);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{message:?} passed");
    assert!(
        stderr.contains(why),
        "{message:?} was refused without {why:?}: {stderr}"
    );
}

#[test]
fn a_subject_alone_passes() {
    assert_passes("fix: a lane is freed when its run is stopped\n");
}

#[test]
fn a_scope_of_several_crates_and_a_breaking_mark_pass() {
    assert_passes("feat(app,tui): the queue band reads the daemon's lanes\n");
    assert_passes("refactor(lang)!: a block's hold is a word of its own\n");
}

#[test]
fn a_body_and_trailers_after_blank_lines_pass() {
    assert_passes(
        "docs: how a commit is laid out\n\nThe hook reads it.\n\nCo-Authored-By: Someone\n",
    );
}

#[test]
fn a_subject_of_exactly_72_characters_passes() {
    let subject = format!("fix: {}", "a".repeat(67));
    assert_eq!(subject.chars().count(), 72);
    assert_passes(&subject);
}

#[test]
fn length_is_counted_in_characters_not_bytes() {
    let subject = format!("fix: {}", "…".repeat(67));
    assert_passes(&subject);
}

#[test]
fn git_comments_and_a_verbose_diff_are_not_read() {
    assert_passes("fix: a lane is freed\n# Please enter the commit message\n# On branch x\n");
    assert_passes(
        "fix: a lane is freed\n\n# ------------------------ >8 ------------------------\n\
         # Do not modify or remove the line above.\ndiff --git a/x b/x\n+An unwrapped body.\n",
    );
}

#[test]
fn messages_git_writes_for_work_in_progress_pass() {
    assert_passes("Merge branch 'lanes'\n");
    assert_passes("fixup! fix: a lane is freed\n");
    assert_passes("squash! fix: a lane is freed\n");
    assert_passes("amend! fix: a lane is freed\n");
}

#[test]
fn a_subject_with_no_type_is_refused() {
    assert_refused("Update the README\n", "not a Conventional Commit");
    assert_refused(
        "Revert \"fix: a lane is freed\"\n",
        "not a Conventional Commit",
    );
}

#[test]
fn a_type_or_scope_out_of_lower_case_is_refused() {
    assert_refused("Fix: a lane is freed\n", "not a Conventional Commit");
    assert_refused("fix(App): a lane is freed\n", "not a Conventional Commit");
}

#[test]
fn an_unknown_type_is_refused() {
    assert_refused("update: a lane is freed\n", "not a Conventional Commit");
}

#[test]
fn a_subject_with_no_space_or_nothing_after_the_colon_is_refused() {
    assert_refused("fix:a lane is freed\n", "not a Conventional Commit");
    assert_refused("fix: \n", "not a Conventional Commit");
}

#[test]
fn a_subject_over_72_characters_is_refused() {
    let subject = format!("fix: {}", "a".repeat(68));
    assert_refused(&subject, "73 characters");
}

#[test]
fn a_subject_ending_in_a_full_stop_is_refused() {
    assert_refused("fix: a lane is freed.\n", "full stop");
}

#[test]
fn a_body_with_no_blank_line_before_it_is_refused() {
    assert_refused(
        "fix: a lane is freed\nwhen its run is stopped\n",
        "blank line",
    );
}

#[test]
fn a_refusal_points_at_the_rule() {
    assert_refused("Update the README\n", "README.md");
}

#[test]
fn an_empty_message_is_left_to_git() {
    assert_passes("# Please enter the commit message\n\n");
}
