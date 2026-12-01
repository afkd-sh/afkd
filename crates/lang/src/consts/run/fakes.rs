//! A test's fakes (§19.6): `test.fake_sh(command, answer)` sets one, and a faked test's `sh`,
//! `exec` and `$` lines are each answered by the last fake whose command they match, with
//! nothing run. A command no fake matches fails the test.

use super::super::{Entries, Value};
use super::{Flow, Frame, Stop};
use crate::ast::{Arg, ShellLine, StrPart};
use crate::dollar::shell_quote_in;
use crate::parser::{ERR_MEMBER, OK_MEMBER};
use crate::resolve::Resolver;

/// The struct a fake `Ok` answer is, as the run's own `sh` result is named.
const PROCESS_RESULT: &str = "afkd.Process_Result";

impl<'p> Resolver<'p, '_> {
    /// `test.fake_sh(command, answer)`: sets a fake for the rest of the running test, which
    /// answers a command that `command` matches. Where no test runs there is none to set.
    pub(super) fn run_fake(&mut self, frame: &mut Frame<'p>, args: &'p [Arg]) -> Flow<()> {
        let (mut command, mut answer) = (None, None);
        let mut positional = 0;
        for arg in args {
            let value = self.run_expr(frame, &arg.value)?;
            match (arg.name.as_ref().map(|name| name.name.as_str()), positional) {
                (Some("command"), _) | (None, 0) => command = Some(value),
                (Some("answer"), _) | (None, 1) => answer = Some(value),
                // Arguments that do not bind are the checker's.
                _ => return Err(Stop::Stuck),
            }
            positional += usize::from(arg.name.is_none());
        }
        let (Some(Value::Str(pattern)), Some(answer)) = (command, answer) else {
            return Err(Stop::Stuck);
        };
        self.fakes
            .as_mut()
            .ok_or(Stop::Stuck)?
            .push((pattern, answer));
        Ok(())
    }

    /// The command text of the `sh` or `exec` call `name` with `args`: `sh`'s `cmd`, or
    /// `exec`'s `argv` joined by single spaces, unquoted. Every argument is evaluated, and the
    /// options, `timeout` and the rest, are ignored.
    pub(super) fn effect_text(
        &mut self,
        frame: &mut Frame<'p>,
        name: &str,
        args: &'p [Arg],
    ) -> Flow<String> {
        let wanted = if name == "exec" { "argv" } else { "cmd" };
        let mut command = None;
        for arg in args {
            let value = self.run_expr(frame, &arg.value)?;
            match arg.name.as_ref().map(|name| name.name.as_str()) {
                Some(given) if given == wanted => command = Some(value),
                None if command.is_none() => command = Some(value),
                _ => {}
            }
        }
        match command {
            Some(Value::Str(line)) if name == "sh" => Ok(line),
            Some(Value::List(items)) if name == "exec" => {
                let mut words = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::Str(word) => words.push(word),
                        _ => return Err(Stop::Stuck),
                    }
                }
                Ok(words.join(" "))
            }
            _ => Err(Stop::Stuck),
        }
    }

    /// A `$` line's command text, as a run writes it: each `#{…}` quoted for the quote it
    /// stands in. A `#{…}` the parser refused a place for is the checker's.
    pub(super) fn shell_text(
        &mut self,
        frame: &mut Frame<'p>,
        line: &'p ShellLine,
    ) -> Flow<String> {
        let mut quotes = line.quotes.iter();
        let mut text = String::new();
        for part in &line.command.parts {
            match part {
                StrPart::Text(part) => text.push_str(part),
                StrPart::Interp(inner) => {
                    let quote = quotes.next().copied().flatten().ok_or(Stop::Stuck)?;
                    let value = self.run_expr(frame, inner)?;
                    let word = value.interp_text().ok_or(Stop::Stuck)?;
                    text.push_str(&shell_quote_in(&word, quote));
                }
            }
        }
        Ok(text)
    }

    /// A `$` line used as a value: its command's answer, an `Ok` or an `Err`.
    pub(super) fn dollar_value(
        &mut self,
        frame: &mut Frame<'p>,
        line: &'p ShellLine,
    ) -> Flow<Value> {
        let text = self.shell_text(frame, line)?;
        self.answer(&text)
    }

    /// A `$` line as a statement: an `Err` answer fails the test as it would fail a run, with
    /// the run's own words.
    pub(super) fn dollar_statement(
        &mut self,
        frame: &mut Frame<'p>,
        line: &'p ShellLine,
    ) -> Flow<()> {
        let text = self.shell_text(frame, line)?;
        match self.answer(&text)? {
            Value::Member { name, mut values } if name == ERR_MEMBER => {
                let message = match values.pop() {
                    Some(Value::Error(fields)) => match fields.get("message") {
                        Some(Value::Str(message)) => message.clone(),
                        _ => return Err(Stop::Stuck),
                    },
                    _ => return Err(Stop::Stuck),
                };
                Err(Stop::Fail(format!("command failed: {text} ({message})")))
            }
            _ => Ok(()),
        }
    }

    /// What the last fake whose command matches `text` answers it: `Ok` of an
    /// `afkd.Process_Result`, or `Err` of the `afkd.Process_Error` its fields build. No fake
    /// matching fails the test.
    pub(super) fn answer(&self, text: &str) -> Flow<Value> {
        let fakes = self.fakes.as_ref().ok_or(Stop::Stuck)?;
        let Some((_, answer)) = fakes
            .iter()
            .rev()
            .find(|(pattern, _)| glob_matches(pattern, text))
        else {
            return Err(Stop::Fail(format!("no test.fake_sh answers {text}")));
        };
        let Value::Member { name, values } = answer else {
            return Err(Stop::Stuck);
        };
        let built = match (name.as_str(), values.as_slice()) {
            (OK_MEMBER, [Value::Str(stdout)]) => Value::Struct {
                name: PROCESS_RESULT.to_owned(),
                fields: Entries::from([
                    ("stdout".to_owned(), Value::Str(stdout.clone())),
                    ("stderr".to_owned(), Value::Str(String::new())),
                    ("duration".to_owned(), Value::Duration(0)),
                ]),
            },
            (ERR_MEMBER, [Value::Map(given)]) => fake_error(given)?,
            _ => return Err(Stop::Stuck),
        };
        Ok(Value::Member {
            name: name.clone(),
            values: vec![built],
        })
    }
}

/// The `afkd.Process_Error` a fake's `Err({ … })` builds: `code` is 1 by default, `message`
/// `exit status <code>`, the output fields empty, and `duration` always `0s`.
fn fake_error(given: &Entries) -> Flow<Value> {
    let code = match given.get("code") {
        None => 1,
        Some(Value::Int(code)) => *code,
        Some(_) => return Err(Stop::Stuck),
    };
    let text = |key: &str, default: String| match given.get(key) {
        None => Ok(default),
        Some(Value::Str(text)) => Ok(text.clone()),
        Some(_) => Err(Stop::Stuck),
    };
    Ok(Value::Error(Entries::from([
        ("code".to_owned(), Value::Int(code)),
        (
            "message".to_owned(),
            Value::Str(text("message", format!("exit status {code}"))?),
        ),
        (
            "stdout".to_owned(),
            Value::Str(text("stdout", String::new())?),
        ),
        (
            "stderr".to_owned(),
            Value::Str(text("stderr", String::new())?),
        ),
        ("duration".to_owned(), Value::Duration(0)),
    ])))
}

/// Whether the whole of `text` matches `pattern`, in which `*` is any text, `/` and spaces
/// included, and every other character stands for itself. Read by characters, one pass with
/// the last `*` to fall back to, so no pattern takes longer than its length times the text's.
pub(super) fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut at, mut on) = (0, 0);
    // Where the last `*` stands in the pattern, and how much of the text it has taken.
    let mut star: Option<(usize, usize)> = None;
    while on < text.len() {
        if pattern.get(at) == Some(&'*') {
            star = Some((at, on));
            at += 1;
        } else if pattern.get(at) == Some(&text[on]) {
            at += 1;
            on += 1;
        } else if let Some((from, taken)) = star {
            star = Some((from, taken + 1));
            (at, on) = (from + 1, taken + 1);
        } else {
            return false;
        }
    }
    pattern[at..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::glob_matches;

    #[test]
    fn a_star_is_any_text_and_the_rest_is_literal() {
        let rows = [
            ("git log --oneline", "git log --oneline", true),
            ("git *", "git log --oneline", true),
            ("git *", "git", false),
            ("git *", "git ", true),
            ("*", "", true),
            ("*", "anything at all", true),
            // `*` takes `/`, spaces and non-ASCII text.
            ("cat *", "cat /etc/hosts and /tmp/a b", true),
            ("cp * /backup/*", "cp 日本/キャッシュ /backup/日本 ✓", true),
            ("echo 日本", "echo 日本", true),
            ("echo 日本", "echo 日", false),
            // The whole command must match: an anchored end, and an anchored start.
            ("git log", "git log --oneline", false),
            ("log", "git log", false),
            ("git *log", "git log --oneline", false),
            ("git *log", "git a log", true),
            ("*.rs", "src/main.rs", true),
            ("*.rs", "src/main.rs.bak", false),
            ("a*b*c", "a--b--c", true),
            ("a*b*c", "a--b--", false),
            ("a*b", "abab", true),
            ("**", "x", true),
            // `?`, `[` and `\` are literal.
            ("ls ?", "ls a", false),
            ("ls ?", "ls ?", true),
            ("ls [ab]", "ls a", false),
            ("ls [ab]", "ls [ab]", true),
            ("echo \\*", "echo \\anything", true),
            ("echo \\*", "echo *", false),
        ];
        for (pattern, text, want) in rows {
            assert_eq!(glob_matches(pattern, text), want, "{pattern:?} on {text:?}");
        }
    }
}
