//! Habits from other languages (reference §16.3): a keyword, a literal or a statement
//! written the way Go, Python, JavaScript, Ruby or a shell would, each reported once
//! with a hint writing its afk form. Each habit's report is a case in
//! `conformance/diagnostics/`; this test pins what a marker cannot say: a habit word's
//! hint is one, and the same in code, in a setting and as a bare-word argument.

use crate::support::{config_dir, typecheck};

const MAIN: (&str, &str) = ("daemon.afk", "import \"apps\"\n");

/// Everything `text`, as the file `apps/habits.afk`, reports.
fn report(text: &str) -> String {
    let dir = config_dir(&[MAIN, ("apps/habits.afk", text)]);
    typecheck(dir.path(), &[], &[])
}

/// The one `hint:` line `text`, as the file `apps/habits.afk`, reports.
#[track_caller]
fn hint_of(text: &str) -> String {
    let out = report(text);
    let hints: Vec<&str> = out
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("hint: "))
        .collect();
    assert_eq!(hints.len(), 1, "one hint expected:\n{out}");
    hints[0].to_owned()
}

#[test]
fn a_habit_word_gets_one_hint_in_code_in_a_setting_and_as_a_bare_word() {
    let code = |word: &str| {
        hint_of(&format!(
            "go :: proc() {{\n  done := {word}\n  $ echo \"#{{done}} ✓\"\n}}\n"
        ))
    };
    let setting = |key: &str, word: &str| {
        hint_of(&format!(
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {{\n  {key} {word}\n  on_run proc(_run: afkd.Run) {{\n    $ make\n  }}\n}}\n"
        ))
    };
    let bare = |word: &str| {
        hint_of(&format!(
            "import \"std:fs\"\ngo :: proc() {{\n  _ = fs.make_dir(\"/srv/キャッシュ\", parents={word})\n}}\n"
        ))
    };
    for word in ["yes", "no", "True", "False", "null", "None", "undefined"] {
        let in_code = code(word);
        assert_eq!(
            setting("autostart", word),
            in_code,
            "{word} in a bool setting"
        );
        assert_eq!(bare(word), in_code, "{word} as a bare-word argument");
    }
    for word in ["null", "None", "undefined"] {
        assert_eq!(
            setting("work_dir", word),
            code(word),
            "{word} in a string setting"
        );
    }
    // `nil` is a keyword, the value only a `T?` holds: no setting or bool parameter is one.
    let never = "only a bool? holds nil; a bool never does";
    assert_eq!(setting("autostart", "nil"), never);
    assert_eq!(bare("nil"), never);
    assert!(code("nil").starts_with("done := takes its type from its value"));
}
