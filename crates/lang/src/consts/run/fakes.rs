//! A test's fakes (§19.6): `test.fake_sh(command, answer)` sets one, and a faked test's `sh`,
//! `exec` and `$` lines are each answered by the last fake whose command they match, with
//! nothing run. A command no fake matches fails the test. `test.fake_http(url, answer)` sets
//! one for the network, and a faked test's `net.http_get`, `net.http_post` and
//! `net.http_request` are each answered by the last fake whose URL they match, with no request
//! sent. `test.fake_fs(files)` writes files into the test's file system, an in-memory tree
//! every faked test starts with, and a faked test's `fs` calls but the withables, and `path.abs`
//! and `path.home`, are each answered by it, with no disk touched. A test's fakes and its file
//! system are dropped when it ends.

use self::fs::{FakeFs, Refused};
use super::super::{Entries, Value};
use super::{Flow, Frame, Stop};
use crate::ast::{Arg, ShellLine, StrPart};
use crate::dollar::shell_quote_in;
use crate::parser::{ERR_MEMBER, OK_MEMBER};
use crate::resolve::Resolver;
use crate::stdlib::StdFn;

mod fs;

/// The struct a fake `Ok` answer is, as the run's own `sh` result is named.
const PROCESS_RESULT: &str = "afkd.Process_Result";

/// The struct a fake HTTP `Ok` answer is, as the run's own http result is named.
const HTTP_RESPONSE: &str = "net.Http_Response";

/// What a running test has faked so far, each as a pattern and its answer, in the order they
/// were set, and its file system.
#[derive(Debug, Default)]
pub(crate) struct Fakes {
    /// `test.fake_sh`'s: a command pattern.
    sh: Vec<(String, Value)>,
    /// `test.fake_http`'s: a URL pattern.
    http: Vec<(String, Value)>,
    /// The test's own file system, which `test.fake_fs` writes files into, fresh for each test.
    fs: FakeFs,
}

impl Fakes {
    /// What the last `test.fake_http` whose URL matches `url` answers it: `Ok` of a
    /// `net.Http_Response`, or `Err` of a `net.Http_Error`; no fake matching fails the test.
    fn http_answer(&self, url: &str) -> Flow<Value> {
        let Some((_, answer)) = self
            .http
            .iter()
            .rev()
            .find(|(pattern, _)| glob_matches(pattern, url))
        else {
            return Err(Stop::Fail(format!("no test.fake_http answers {url}")));
        };
        let Value::Member { name, values } = answer else {
            return Err(Stop::Stuck);
        };
        let built = match (name.as_str(), values.as_slice()) {
            (OK_MEMBER, [Value::Map(given)]) => fake_response(given)?,
            (ERR_MEMBER, [Value::Map(given)]) => match given.get("message") {
                Some(Value::Str(message)) => Value::Error(Entries::from([(
                    "message".to_owned(),
                    Value::Str(message.clone()),
                )])),
                _ => return Err(Stop::Stuck),
            },
            _ => return Err(Stop::Stuck),
        };
        Ok(Value::Member {
            name: name.clone(),
            values: vec![built],
        })
    }
}

impl<'p> Resolver<'p, '_> {
    /// `test.fake_sh(command, answer)`, `test.fake_http(url, answer)` or `test.fake_fs(files)`,
    /// `fake`: sets a fake for the rest of the running test, which answers a command, or a URL,
    /// that its first argument matches, or writes files into the test's file system. Where no
    /// test runs there is none to set.
    pub(super) fn run_fake(
        &mut self,
        frame: &mut Frame<'p>,
        fake: &StdFn,
        args: &'p [Arg],
    ) -> Flow<()> {
        if fake.name == "fake_fs" {
            return self.run_fake_fs(frame, args);
        }
        let first = if fake.name == "fake_http" {
            "url"
        } else {
            "command"
        };
        let (mut pattern, mut answer) = (None, None);
        let mut positional = 0;
        for arg in args {
            let value = self.run_expr(frame, &arg.value)?;
            match (arg.name.as_ref().map(|name| name.name.as_str()), positional) {
                (Some(name), _) if name == first => pattern = Some(value),
                (None, 0) => pattern = Some(value),
                (Some("answer"), _) | (None, 1) => answer = Some(value),
                // Arguments that do not bind are the checker's.
                _ => return Err(Stop::Stuck),
            }
            positional += usize::from(arg.name.is_none());
        }
        let (Some(Value::Str(pattern)), Some(answer)) = (pattern, answer) else {
            return Err(Stop::Stuck);
        };
        let fakes = self.fakes.as_mut().ok_or(Stop::Stuck)?;
        match fake.name {
            "fake_sh" => fakes.sh.push((pattern, answer)),
            "fake_http" => fakes.http.push((pattern, answer)),
            _ => return Err(Stop::Stuck),
        }
        Ok(())
    }

    /// `test.fake_fs(files)`: writes `files`, a path to its text, into the running test's file
    /// system, in the byte-wise order of the paths, with the directories missing above each. A
    /// path that cannot be written fails the test.
    fn run_fake_fs(&mut self, frame: &mut Frame<'p>, args: &'p [Arg]) -> Flow<()> {
        let mut files = None;
        let mut positional = 0;
        for arg in args {
            let value = self.run_expr(frame, &arg.value)?;
            match (arg.name.as_ref().map(|name| name.name.as_str()), positional) {
                (Some("files"), _) | (None, 0) => files = Some(value),
                // Arguments that do not bind are the checker's.
                _ => return Err(Stop::Stuck),
            }
            positional += usize::from(arg.name.is_none());
        }
        let Some(Value::Map(files)) = files else {
            return Err(Stop::Stuck);
        };
        let fakes = self.fakes.as_mut().ok_or(Stop::Stuck)?;
        fakes.fs.seed(&files).map_err(refusal)
    }

    /// The answer of the test's file system to the `fs` or `path` call `f` with `args`, each
    /// argument evaluated and measured as a std call's are, and the answer too. A file that
    /// grows past what one value holds stops the test.
    pub(super) fn fs_answer(
        &mut self,
        frame: &mut Frame<'p>,
        f: &StdFn,
        args: &'p [Arg],
    ) -> Flow<Value> {
        let mut passed = Vec::with_capacity(args.len());
        for arg in args {
            let name = arg.name.as_ref().map(|name| name.name.as_str());
            let value = self.run_expr(frame, &arg.value)?;
            self.measured(&value)?;
            passed.push((name, value));
        }
        let zone = self.opts.zone;
        let fakes = self.fakes.as_mut().ok_or(Stop::Stuck)?;
        let answer = fakes.fs.call(f.name, passed, zone).map_err(refusal)?;
        self.measured(&answer)?;
        Ok(answer)
    }

    /// The URL of the `net` call `f` with `args`: its `url` argument, by name or by position,
    /// 0 for `http_get` and `http_post` and 1 for `http_request`. Every argument is evaluated,
    /// and the options, `headers`, `timeout`, `body` and `method`, are ignored.
    pub(super) fn http_url(
        &mut self,
        frame: &mut Frame<'p>,
        f: &StdFn,
        args: &'p [Arg],
    ) -> Flow<String> {
        // A method written by name leaves the URL first among the arguments written bare.
        let named_method = args
            .iter()
            .any(|arg| arg.name.as_ref().is_some_and(|name| name.name == "method"));
        let url_at = usize::from(f.name == "http_request" && !named_method);
        let mut url = None;
        let mut positional = 0;
        for arg in args {
            let value = self.run_expr(frame, &arg.value)?;
            match arg.name.as_ref().map(|name| name.name.as_str()) {
                Some("url") => url = Some(value),
                None if positional == url_at => url = Some(value),
                _ => {}
            }
            positional += usize::from(arg.name.is_none());
        }
        match url {
            Some(Value::Str(url)) => Ok(url),
            _ => Err(Stop::Stuck),
        }
    }

    /// What the last `test.fake_http` whose URL matches `url` answers it: `Ok` of a
    /// `net.Http_Response`, whose `headers` are `{ }` unless given, or `Err` of the
    /// `net.Http_Error` its `message` builds. No fake matching fails the test.
    pub(super) fn http_answer(&self, url: &str) -> Flow<Value> {
        self.fakes.as_ref().ok_or(Stop::Stuck)?.http_answer(url)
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
            .sh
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

/// The stop a file system's refusal is: the checker's for an argument it rules out, the test's
/// failure for a file it cannot write, and a value's bound for a tree or a file grown past it.
fn refusal(refused: Refused) -> Stop {
    match refused {
        Refused::Stuck => Stop::Stuck,
        Refused::TooLarge(over) => Stop::TooLarge(over),
        Refused::Failed(message) => Stop::Fail(message),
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

/// The `net.Http_Response` a fake's `Ok({ … })` builds: `status` and `body` as given, and
/// `headers` as given or `{ }`.
fn fake_response(given: &Entries) -> Flow<Value> {
    let status = match given.get("status") {
        Some(Value::Int(status)) => Value::Int(*status),
        _ => return Err(Stop::Stuck),
    };
    let body = match given.get("body") {
        Some(Value::Str(body)) => Value::Str(body.clone()),
        _ => return Err(Stop::Stuck),
    };
    let headers = match given.get("headers") {
        None => Value::Map(Entries::new()),
        Some(headers @ Value::Map(_)) => headers.clone(),
        Some(_) => return Err(Stop::Stuck),
    };
    Ok(Value::Struct {
        name: HTTP_RESPONSE.to_owned(),
        fields: Entries::from([
            ("status".to_owned(), status),
            ("headers".to_owned(), headers),
            ("body".to_owned(), body),
        ]),
    })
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
    use super::{glob_matches, Fakes};
    use crate::consts::run::Stop;
    use crate::consts::{Entries, Value};

    /// `Ok({ status, body })` as a test's `test.fake_http` is handed it, with `headers` too
    /// when given.
    fn ok(status: i64, body: &str, headers: Option<Entries>) -> Value {
        let mut given = Entries::from([
            ("status".to_owned(), Value::Int(status)),
            ("body".to_owned(), Value::Str(body.to_owned())),
        ]);
        if let Some(headers) = headers {
            given.insert("headers".to_owned(), Value::Map(headers));
        }
        Value::Member {
            name: "Ok".to_owned(),
            values: vec![Value::Map(given)],
        }
    }

    /// The `net.Http_Response` an `Ok` answer holds.
    fn response(answer: Value) -> (String, Entries) {
        match answer {
            Value::Member { name, mut values } if name == "Ok" => match values.pop() {
                Some(Value::Struct { name, fields }) => (name, fields),
                other => panic!("not a struct: {other:?}"),
            },
            other => panic!("not an Ok: {other:?}"),
        }
    }

    #[test]
    fn an_http_answer_defaults_its_headers_and_the_last_fake_wins() {
        let mut fakes = Fakes::default();
        fakes
            .http
            .push(("https://a.test/*".to_owned(), ok(200, "first", None)));
        let headers = Entries::from([("x".to_owned(), Value::Str("y".to_owned()))]);
        fakes.http.push((
            "https://a.test/v2/*".to_owned(),
            ok(201, "日本", Some(headers.clone())),
        ));
        let answered = |fakes: &Fakes, url| {
            let Ok(answer) = fakes.http_answer(url) else {
                panic!("{url} is not answered");
            };
            response(answer)
        };
        let (name, fields) = answered(&fakes, "https://a.test/v1/x");
        assert_eq!(name, "net.Http_Response");
        assert_eq!(fields.get("status"), Some(&Value::Int(200)));
        assert_eq!(fields.get("body"), Some(&Value::Str("first".to_owned())));
        assert_eq!(fields.get("headers"), Some(&Value::Map(Entries::new())));
        let (_, fields) = answered(&fakes, "https://a.test/v2/x");
        assert_eq!(fields.get("status"), Some(&Value::Int(201)));
        assert_eq!(fields.get("body"), Some(&Value::Str("日本".to_owned())));
        assert_eq!(fields.get("headers"), Some(&Value::Map(headers)));
    }

    #[test]
    fn an_http_err_answer_builds_the_error_and_no_match_fails() {
        let mut fakes = Fakes::default();
        let given = Entries::from([("message".to_owned(), Value::Str("refused".to_owned()))]);
        fakes.http.push((
            "*".to_owned(),
            Value::Member {
                name: "Err".to_owned(),
                values: vec![Value::Map(given.clone())],
            },
        ));
        let Ok(Value::Member { name, values }) = fakes.http_answer("http://x") else {
            panic!("not answered");
        };
        assert_eq!((name.as_str(), values), ("Err", vec![Value::Error(given)]));
        // A `test.fake_sh` fake does not answer a URL.
        let mut fakes = Fakes::default();
        fakes.sh.push(("*".to_owned(), ok(1, "", None)));
        let Err(Stop::Fail(message)) = fakes.http_answer("http://x/y") else {
            panic!("answered");
        };
        assert_eq!(message, "no test.fake_http answers http://x/y");
    }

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
