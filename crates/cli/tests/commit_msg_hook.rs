//! The commit-message contract: **`tools/commit-msg` refuses a message that is not
//! laid out the way CONTRIBUTING.md's *Working on the code* says**, and lets through the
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

#[test]
fn a_message_laid_out_by_the_rule_or_left_to_git_passes() {
    let longest = format!("fix: {}", "a".repeat(67));
    assert_eq!(longest.chars().count(), 72);
    // 72 characters in more than 72 bytes: the length is counted in characters.
    let wide = format!("fix: {}", "…".repeat(67));
    for message in [
        "fix: a lane is freed when its run is stopped\n",
        // A scope of several crates, and a breaking mark.
        "feat(app,tui): the queue band reads the daemon's lanes\n",
        "refactor(lang)!: a block's hold is a word of its own\n",
        // A body and trailers after blank lines.
        "docs: how a commit is laid out\n\nThe hook reads it.\n\nRefs: ENG-12\n",
        &longest,
        &wide,
        // Git's comments and a verbose diff are not read.
        "fix: a lane is freed\n# Please enter the commit message\n# On branch x\n",
        "fix: a lane is freed\n\n# ------------------------ >8 ------------------------\n\
         # Do not modify or remove the line above.\ndiff --git a/x b/x\n+An unwrapped body.\n",
        // Messages git writes for work in progress.
        "Merge branch 'lanes'\n",
        "fixup! fix: a lane is freed\n",
        "squash! fix: a lane is freed\n",
        "amend! fix: a lane is freed\n",
        // An empty message is left to git.
        "# Please enter the commit message\n\n",
    ] {
        let out = check(message);
        assert!(
            out.status.success(),
            "{message:?} was refused: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_message_that_breaks_the_rule_is_refused_with_why() {
    const NOT_CONVENTIONAL: &str = "not a Conventional Commit";
    let too_long = format!("fix: {}", "a".repeat(68));
    for (message, why) in [
        // No type.
        ("Update the README\n", NOT_CONVENTIONAL),
        ("Revert \"fix: a lane is freed\"\n", NOT_CONVENTIONAL),
        // A type or scope out of lower case.
        ("Fix: a lane is freed\n", NOT_CONVENTIONAL),
        ("fix(App): a lane is freed\n", NOT_CONVENTIONAL),
        // An unknown type.
        ("update: a lane is freed\n", NOT_CONVENTIONAL),
        // No space, or nothing, after the colon.
        ("fix:a lane is freed\n", NOT_CONVENTIONAL),
        ("fix: \n", NOT_CONVENTIONAL),
        (&too_long, "73 characters"),
        ("fix: a lane is freed.\n", "full stop"),
        (
            "fix: a lane is freed\nwhen its run is stopped\n",
            "blank line",
        ),
        // A refusal points at the rule.
        ("Update the README\n", "CONTRIBUTING.md"),
    ] {
        let out = check(message);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{message:?} passed");
        assert!(
            stderr.contains(why),
            "{message:?} was refused without {why:?}: {stderr}"
        );
    }
}
