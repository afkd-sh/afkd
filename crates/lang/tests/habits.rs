//! Habits from other languages (lang-v2 §18.2): a keyword, a literal or a statement
//! written the way Go, Python, JavaScript, Ruby or a shell would, each reported once
//! with a hint writing its v2 form. Each golden is the whole rendered output of a load,
//! resolve and check, so a cascade would show.

mod support;

use support::{assert_text, config_dir, typecheck};

const MAIN: (&str, &str) = ("daemon.afkd", "import \"apps\"\n");

/// Everything `text`, as the file `apps/habits.afkd`, reports.
fn report(text: &str) -> String {
    let dir = config_dir(&[MAIN, ("apps/habits.afkd", text)]);
    typecheck(dir.path(), &[], &[])
}

#[test]
fn let_var_const_say_to_declare_with_colon_eq_or_double_colon() {
    let out = report(
        r##"
const LIMIT = 3
let limit = 3
var banner = [
  "日本",
]

announce :: proc(name: string) {
  let label = "日本 ✓ #{name}"
  var tries = 3
  const X = 1
  let ports = [
    80,
    443,
  ]
  let motd := "a long message of the day that runs well past sixty characters — 長い ✓"
  $ echo #{label} #{tries} #{X} #{len(ports)} #{motd}
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:2:1: error: `const` is not a keyword
const LIMIT = 3
^^^^^
  hint: a constant is declared with `::`: write `LIMIT :: 3`
apps/habits.afkd:3:1: error: `let` is not a keyword
let limit = 3
^^^
  hint: a constant is declared with `::`: write `LIMIT :: 3`
apps/habits.afkd:4:1: error: `var` is not a keyword
var banner = [
^^^
  hint: a constant is declared with `::`: write `BANNER :: …`
apps/habits.afkd:9:3: error: `let` is not a keyword
  let label = "日本 ✓ #{name}"
  ^^^
  hint: a local is declared with `:=`: write `label := "日本 ✓ #{name}"`
apps/habits.afkd:10:3: error: `var` is not a keyword
  var tries = 3
  ^^^
  hint: a local is declared with `:=`: write `tries := 3`
apps/habits.afkd:11:3: error: `const` is not a keyword
  const X = 1
  ^^^^^
  hint: a local is declared with `:=`: write `x := 1`
apps/habits.afkd:12:3: error: `let` is not a keyword
  let ports = [
  ^^^
  hint: a local is declared with `:=`: write `ports := …`
apps/habits.afkd:16:3: error: `let` is not a keyword
  let motd := "a long message of the day that runs well past sixty characters — 長い ✓"
  ^^^
  hint: a local is declared with `:=`: write `motd := "a long message of the day that runs well past sixty charact…`
apps/habits.afkd:11:9: error: local "X" is not lower_snake
  const X = 1
        ^
  hint: rename it to "x"
"##,
    );
}

#[test]
fn fn_def_function_func_say_to_declare_a_proc() {
    let out = report(
        r##"
fn deploy(repo) {
  $ make deploy
}

def build_all() {
  $ make
}

function notifyTeam(msg) {
  $ echo "#{msg} ✓"
}

func Cleanup() {
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:2:1: error: `fn` is not a keyword
fn deploy(repo) {
^^
  hint: a proc is declared with `::`: write `deploy :: proc(…) { … }`
apps/habits.afkd:6:1: error: `def` is not a keyword
def build_all() {
^^^
  hint: a proc is declared with `::`: write `build_all :: proc(…) { … }`
apps/habits.afkd:10:1: error: `function` is not a keyword
function notifyTeam(msg) {
^^^^^^^^
  hint: a proc is declared with `::`: write `notify_team :: proc(…) { … }`
apps/habits.afkd:14:1: error: `func` is not a keyword
func Cleanup() {
^^^^
  hint: a proc is declared with `::`: write `cleanup :: proc(…) { … }`
"##,
    );
}

#[test]
fn null_words_say_there_is_no_null() {
    let out = report(
        r##"import "core"; import "core:schedule"
TOKEN :: null

check :: proc(name: string) {
  last := nil
  if name == undefined {
    $ echo "名前なし"
  }
}

site :: service(manual) {
  work_dir None
  on_run(run: core.Run) {
    $ make
  }
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:2:10: error: unknown name "null"
TOKEN :: null
         ^^^^
  hint: afkd spells "no value" nil, and only a T? holds it
apps/habits.afkd:6:14: error: unknown name "undefined"
  if name == undefined {
             ^^^^^^^^^
  hint: afkd spells "no value" nil, and only a T? holds it
apps/habits.afkd:5:11: error: nil has no type of its own
  last := nil
          ^^^
  hint: last := takes its type from its value: start last from a T? (a T? parameter, a proc that returns T?, env.get(name), a map read m[k]), then check it with if last != nil { … } or read it with last ?? …
apps/habits.afkd:12:12: error: unknown name "None"
  work_dir None
           ^^^^
  hint: afkd spells "no value" nil, and only a T? holds it
"##,
    );
}

#[test]
fn assigning_an_undeclared_name_says_to_declare_it() {
    let out = report(
        r##"
greet :: proc() {
  label = "日本"
  $ echo #{label}
  if label == "x" {
    $ echo same
  }
  count += 1
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:3:3: error: "label" is not declared
  label = "日本"
  ^^^^^
  hint: declare it with `:=`: write `label := "日本"`
apps/habits.afkd:8:3: error: unknown name "count"
  count += 1
  ^^^^^
"##,
    );
}

#[test]
fn elif_elsif_and_else_if_on_a_new_line_say_where_else_goes() {
    let out = report(
        r##"
pick :: proc(n: int, name: string) {
  if n > 1 {
    $ echo many
  }
  elif n == 1 {
    $ echo one
  }
  if n == 0 {
    $ echo none
  } elsif n < 0 {
    $ echo negative
  }
  if n > 9 {
    $ echo big
  }
  else if n > 5 {
    $ echo mid
  }
  if n == 2 {
    $ echo two
  }
  elif name {
    $ echo "名前 #{name}"
  }
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:6:3: error: `elif` is not a keyword
  elif n == 1 {
  ^^^^
  hint: write `} else if … {` on the closing brace's line
apps/habits.afkd:11:5: error: `elsif` is not a keyword
  } elsif n < 0 {
    ^^^^^
  hint: write `} else if … {` on the closing brace's line
apps/habits.afkd:17:3: error: `else` must follow `}` on the same line
  else if n > 5 {
  ^^^^
  hint: write `} else if … {`
apps/habits.afkd:23:3: error: `elif` is not a keyword
  elif name {
  ^^^^
  hint: write `} else if … {` on the closing brace's line
apps/habits.afkd:23:8: error: a condition is a bool, found string
  elif name {
       ^^^^
  hint: compare it: name != ""
"##,
    );
}

#[test]
fn while_says_loops_are_bounded() {
    let out = report(
        r##"
drain :: proc(n: int, done: bool) {
  while n > 0 {
    $ echo #{n}
  }
  while !done {
    $ echo waiting
  }
  while (n > 0) {
    $ echo again
  }
  $ echo drained
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:3:3: error: `while` is not a keyword
  while n > 0 {
  ^^^^^
  hint: loops are bounded: write `for _ in 0..<n { … }`
apps/habits.afkd:6:3: error: `while` is not a keyword
  while !done {
  ^^^^^
  hint: loops are bounded: write `for _ in 0..<n { … }`
apps/habits.afkd:9:3: error: `while` is not a keyword
  while (n > 0) {
  ^^^^^
  hint: loops are bounded: write `for _ in 0..<n { … }`
"##,
    );
}

#[test]
fn single_quotes_say_to_use_double_quotes() {
    let out = report(
        r##"
draft :: proc() {
  label := 'ドラフト ✓'
  $ echo #{label}
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:3:12: error: unexpected character `'`
  label := 'ドラフト ✓'
           ^^^^^^^^^^^^
  hint: strings are written in double quotes: "ドラフト ✓"
"##,
    );
}

#[test]
fn hash_comments_say_to_use_slashes() {
    let out = report(
        r##"
deploy :: proc() {
  $ make deploy
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:2:1: error: `#` does not start a comment
^
  hint: use `//`
"##,
    );
}

#[test]
fn capitalised_and_yes_no_booleans_say_true_or_false() {
    let out = report(
        r##"
flags :: proc() {
  verbose := True
  quiet := False
  dry := no
  if yes {
    $ echo "#{verbose} #{quiet} #{dry}"
  }
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:3:14: error: unknown name "True"
  verbose := True
             ^^^^
  hint: did you mean "true"?
apps/habits.afkd:4:12: error: unknown name "False"
  quiet := False
           ^^^^^
  hint: did you mean "false"?
apps/habits.afkd:5:10: error: unknown name "no"
  dry := no
         ^^
  hint: did you mean "false"?
apps/habits.afkd:6:6: error: unknown name "yes"
  if yes {
     ^^^
  hint: did you mean "true"?
"##,
    );
}

#[test]
fn adding_a_number_to_a_string_says_to_interpolate() {
    // Two strings join; a number never converts, so the hint writes one string.
    let out = report(
        r##"
greet :: proc(first: string, last: string, tries: int) {
  full := first + " " + last
  label := "try " + tries
  $ echo #{full} #{label}
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:4:12: error: cannot apply + to string and int
  label := "try " + tries
           ^^^^^^^^^^^^^^
  hint: write "try #{tries}"
"##,
    );
}

#[test]
fn returning_a_value_from_a_slot_says_slots_return_nothing() {
    let out = report(
        r##"import "core"; import "core:schedule"
site :: service(manual) {
  on_run(run: core.Run) {
    $ make
    return "done ✓"
  }
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:5:12: error: a slot returns no value
    return "done ✓"
           ^^^^^^^^
  hint: a slot returns nothing: write `return` alone, keep the value in a local, or `fail(reason)`
"##,
    );
}

#[test]
fn a_slot_without_parentheses_says_to_write_them() {
    let out = report(
        r##"import "core:schedule"
site :: service(manual) {
  on_run {
    $ make
  }
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:3:3: error: slot "on_run" needs parentheses
  on_run {
  ^^^^^^
  hint: write on_run(run: core.Run) { … }
"##,
    );
}

/// The one `hint:` line `text`, as the file `apps/habits.afkd`, reports.
#[track_caller]
fn hint_of(text: &str) -> String {
    let out = report(text);
    let hints: Vec<&str> = out
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("hint: "))
        .collect();
    assert_eq!(hints.len(), 1, "one hint expected:\n{out}");
    hints[0].to_string()
}

#[test]
fn a_habit_word_gets_one_hint_in_code_in_a_setting_and_as_a_bare_word() {
    let code = |word: &str| {
        hint_of(&format!(
            "go :: proc() {{\n  ok := {word}\n  $ echo \"#{{ok}} ✓\"\n}}\n"
        ))
    };
    let setting = |key: &str, word: &str| {
        hint_of(&format!(
            "import \"core\"; import \"core:schedule\"\nsite :: service(manual) {{\n  {key} {word}\n  on_run(run: core.Run) {{\n    $ make\n  }}\n}}\n"
        ))
    };
    let bare = |word: &str| {
        hint_of(&format!(
            "import \"core:fs\"\ngo :: proc() {{\n  _ = fs.make_dir(\"/srv/キャッシュ\", parents={word})\n}}\n"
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
    assert!(code("nil").starts_with("ok := takes its type from its value"));
}

#[test]
fn names_spelled_like_other_languages_keywords_still_work() {
    // Each trigger needs a word right before a name or value, which no v2 code has.
    let out = report(
        r##"
while :: proc(n: int) {
  $ echo "#{n} ✓"
}

go :: proc(n: int) {
  let := "日本"
  if n > 0 {
    $ echo #{let}
  }
  elif := n
  while(elif)
  var := [
    "長い",
  ]
  $ echo #{len(var)}
}
"##,
    );
    assert_text(&out, "");
}

#[test]
fn a_let_hint_quotes_only_a_name_and_value_that_parsed() {
    // A shape that is not `name = value` gives no name to quote, and a value that does
    // not parse to the end of its line is not quoted as if it were the whole value.
    let out = report(
        r##"
const F = () => 1
let greeting = "こんにちは" + => "!"

announce :: proc() {
  let mut tries = 1
  var count int
  let f = () => 1
  let label = "日本 ✓" ++ "!"
  $ echo done
}
"##,
    );
    assert_text(
        &out,
        r##"apps/habits.afkd:2:1: error: `const` is not a keyword
const F = () => 1
^^^^^
  hint: a constant is declared with `::`: write `F :: …`
apps/habits.afkd:3:1: error: `let` is not a keyword
let greeting = "こんにちは" + => "!"
^^^
  hint: a constant is declared with `::`: write `GREETING :: …`
apps/habits.afkd:6:3: error: `let` is not a keyword
  let mut tries = 1
  ^^^
  hint: a local is declared with `:=`: write `name := value`
apps/habits.afkd:7:3: error: `var` is not a keyword
  var count int
  ^^^
  hint: a local is declared with `:=`: write `name := value`
apps/habits.afkd:8:3: error: `let` is not a keyword
  let f = () => 1
  ^^^
  hint: a local is declared with `:=`: write `f := …`
apps/habits.afkd:8:12: error: expected an expression, found `)`
  let f = () => 1
           ^
apps/habits.afkd:9:3: error: `let` is not a keyword
  let label = "日本 ✓" ++ "!"
  ^^^
  hint: a local is declared with `:=`: write `label := …`
apps/habits.afkd:9:23: error: expected an expression, found `+`
  let label = "日本 ✓" ++ "!"
                        ^
"##,
    );
}
