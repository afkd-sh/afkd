//! The std namespaces (lang-v2 §14.2-§14.5, §14.8-§14.19) and `float`, `int`, `has_key`,
//! `contains`, `sort`, `reverse`, `slice`, `unique`, `keys` and `values` (§14.1): each over
//! the seam or the interpreter's leaf that does it, its outcome a value, `nil` or a
//! package's error, or an `afkd.Process_Result`; and the agent packages' `session`
//! (§9.5), which only makes a value. `time.now` reads both clocks, and it, the other `time`
//! calls but `time.sleep`, the json getters, `json.decode` and `json.encode`,
//! `afkd.get_capacity` in a daemon's run, `io.read_line`, which asks the run's reporter,
//! `io.print`, `io.println` and `io.eprintln`, which write through the command seam,
//! `os.platform`, `os.hostname` and `os.which`, which read the host seam, `hash.sha256` and
//! `hash.sha256_file`, which reads through the file seam, the `re`, `math`, `csv` and `str`
//! calls, and the `path` calls, of which `path.home` reads the host seam, open no node. A
//! script's `afkd` call on a service or a lane opens a `Lifecycle` node around the request its
//! reporter sends to the daemon. The `git` calls but `git.worktree` run in [`super::git`],
//! each as a `Cmd` node. An `http` call opens an `Http` node around the request it sends
//! through the http seam. `fs.list_dir`, `fs.glob`, `fs.stat`, `fs.copy`, `fs.move`,
//! `fs.append_file` and `fs.symlink` run in [`super::fs`], where the three reads open no node
//! either.

use std::io;
use std::time::{Duration, Instant};

use afkd_lang::ast::{BinaryOp, DefKind};
use afkd_lang::ir::{self, Arg, DefRef};
use afkd_lang::{fold_name, Float, LifecycleAction, Queue, ReplyShape, MAX_QUEUE_CAPACITY};

use super::csv;
use super::frame::Frame;
use super::hash;
use super::json::{self, Want};
use super::leaves::{control_of, targets_self};
use super::math;
use super::path;
use super::re;
use super::str;
use super::value::{self, outcome, record, CallError, Session, Time, Val};
use super::{expected, ms, spelled, Evaluator, Fault, Interpreter, SelfAction};
use crate::command::ShellRequest;
use crate::context::RunContext;
use crate::control::{LifecycleOutcome, QUIT_REFUSAL};
use crate::daemoncall::{Daemon, DaemonReply, DaemonRequest, DaemonTarget};
use crate::http::{host_of, with_content_type, HttpRequest, HttpResponse};
use crate::log::LogStream;
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus, OutSize};
use crate::wallclock::UNIX_SECONDS;

/// `afkd.*`'s default `timeout` (§14.3): it bounds a wait only.
const WAIT_TIMEOUT: Duration = Duration::from_mins(10);

/// `sh`'s default `timeout` (§14.1), which bounds a `$` line and the `git.*` calls too.
pub(super) const SH_TIMEOUT: Duration = Duration::from_mins(10);

/// An http call's default `timeout` (§14.17), which bounds the whole call.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

impl Evaluator<'_, '_> {
    /// `fs.read_file(path)`'s result (§14.2): `.ok` of the file's text, or `.err` of the
    /// `fs.Error` of why it could not be read, whose `message` is the bare reason. A fault is
    /// an argument the checker rules out.
    fn fs_read_file(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let given = string(frame, path, "fs.read_file's path")?;
        let path = ctx.resolve_path(&given);
        Ok(outcome(match self.seams.fs.read(&path) {
            Ok(text) => Ok(Val::Str(text)),
            Err(err) => Err(CallError::new(read_reason(&err)).with("path", given)),
        }))
    }

    /// `hash.sha256_file(path)`'s result (§14.13): `.ok` of the SHA-256 of the file's bytes,
    /// read in pieces, or `.err` of the `hash.Error` of why it could not be read, worded as
    /// `fs.read_file`'s. A fault is an argument the checker rules out.
    fn hash_sha256_file(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let given = string(frame, path, "hash.sha256_file's path")?;
        let path = ctx.resolve_path(&given);
        let digest = self.seams.fs.open(&path).and_then(hash::sha256_read);
        Ok(outcome(match digest {
            Ok(digest) => Ok(Val::Str(digest)),
            Err(err) => Err(CallError::new(read_reason(&err)).with("path", given)),
        }))
    }

    /// `slice(xs, from, ~to)` (§14.1): the items of a list, or the characters of a string,
    /// from `from` up to `to`, each index clamped to its length, so it never fails. A fault
    /// is an argument the checker rules out.
    fn slice(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [xs, from, to] = self.bind(frame, args, ["xs", "from", "to"], ctx)?;
        let from = match from {
            Some(Val::Int(from)) => from,
            other => return Err(frame.fault(expected_opt("slice's from", "an int", other))),
        };
        let to = match to {
            None | Some(Val::Nil) => None,
            Some(Val::Int(to)) => Some(to),
            Some(other) => return Err(frame.fault(expected("slice's to", "an int", &other))),
        };
        match xs {
            Some(Val::List(mut items)) => {
                let range = value::clamp_range(items.len(), from, to);
                Ok(Val::List(items.drain(range).collect()))
            }
            Some(Val::Str(text)) => {
                let range = value::clamp_range(text.chars().count(), from, to);
                let taken = text.chars().skip(range.start).take(range.len());
                Ok(Val::Str(taken.collect()))
            }
            _ => Err(frame.fault("slice takes a list or a str")),
        }
    }

    /// A `math` call's value (§14.15), or the fault of why it has none, named for the
    /// function: no math function hands back an error. A fault of another wording is an
    /// argument the checker rules out.
    fn math(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let done = match name {
            "round" => {
                let [x, places] = self.bind(frame, args, ["x", "places"], ctx)?;
                let x = float(frame, x, "math.round's x")?;
                let places = match places {
                    None => 0,
                    Some(Val::Int(n)) => n,
                    Some(other) => {
                        return Err(frame.fault(expected("math.round's places", "an int", &other)))
                    }
                };
                math::round(x, places).map(Val::Float)
            }
            "floor" | "ceil" => {
                let [x] = self.bind(frame, args, ["x"], ctx)?;
                let x = float(frame, x, &format!("math.{name}'s x"))?;
                let whole = if name == "floor" {
                    math::floor(x)
                } else {
                    math::ceil(x)
                };
                whole.map(Val::Float)
            }
            "pow" => {
                let [x, y] = self.bind(frame, args, ["x", "y"], ctx)?;
                let x = float(frame, x, "math.pow's x")?;
                let y = float(frame, y, "math.pow's y")?;
                math::pow(x, y).map(Val::Float)
            }
            "abs" => match self.bind(frame, args, ["x"], ctx)? {
                [Some(x @ (Val::Int(_) | Val::Float(_)))] => math::abs(x),
                [other] => {
                    return Err(frame.fault(expected_opt(
                        "math.abs's x",
                        "an int or a float",
                        other,
                    )))
                }
            },
            "sum" => {
                let [xs, zero] = self.bind(frame, args, ["xs", "zero"], ctx)?;
                let xs = numbers(frame, xs, "math.sum's xs")?;
                math::sum(xs, zero.unwrap_or(Val::Int(0)))
            }
            _ => {
                let [xs] = self.bind(frame, args, ["xs"], ctx)?;
                let xs = numbers(frame, xs, &format!("math.{name}'s xs"))?;
                let beats = if name == "min" {
                    BinaryOp::Lt
                } else {
                    BinaryOp::Gt
                };
                math::extreme(xs, beats)
            }
        };
        done.map_err(|reason| frame.fault(format!("math.{name}: {reason}")))
    }

    /// A `csv` call's value (§14.16): a decoder's rows and `nil`, or `[]` and the `csv.Error`
    /// of where the text is not CSV; `encode`'s text. A separator the call cannot take fails
    /// the run, named for the function, as the checker refuses a literal one at load.
    fn csv(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let first = if name == "encode" { "rows" } else { "text" };
        let [value, sep] = self.bind(frame, args, [first, "sep"], ctx)?;
        let sep = match sep {
            None => ',',
            sep => {
                let sep = string(frame, sep, &format!("csv.{name}'s sep"))?;
                afkd_lang::csv::separator(&sep)
                    .map_err(|reason| frame.fault(format!("csv.{name}: {reason}")))?
            }
        };
        if name == "encode" {
            let rows = string_rows(frame, value, "csv.encode's rows")?;
            return Ok(Val::Str(csv::encode(&rows, sep)));
        }
        let text = string(frame, value, &format!("csv.{name}'s text"))?;
        let strings = |fields: Vec<String>| Val::List(fields.into_iter().map(Val::Str).collect());
        let rows = if name == "decode" {
            csv::decode(&text, sep).map(|maps| {
                maps.into_iter()
                    .map(|map| Val::Map(map.into_iter().map(|(k, v)| (k, Val::Str(v))).collect()))
                    .collect()
            })
        } else {
            csv::decode_rows(&text, sep).map(|rows| rows.into_iter().map(strings).collect())
        };
        Ok(outcome(match rows {
            Ok(rows) => Ok(Val::List(rows)),
            Err(err) => Err(CallError::new(err.message)
                .with_int("line", err.line)
                .with_int("column", err.column)),
        }))
    }

    /// An http call's result (§14.17), its request sent as an `Http` node labelled with its
    /// method and host, and relabelled with the status an answer gives: `.ok` of the response,
    /// whatever its status; or `.err` of the `http.Error` of why no answer came. A negative
    /// timeout fails the run; a fault of another wording is an argument the checker rules out.
    fn http(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (method, url, body, headers, timeout) = match name {
            "get" => {
                let [url, headers, timeout] =
                    self.bind(frame, args, ["url", "headers", "timeout"], ctx)?;
                ("GET".to_owned(), url, None, headers, timeout)
            }
            "post" => {
                let [url, body, headers, timeout] =
                    self.bind(frame, args, ["url", "body", "headers", "timeout"], ctx)?;
                let body = string(frame, body, "http.post's body")?;
                ("POST".to_owned(), url, Some(body), headers, timeout)
            }
            _ => {
                let [method, url, body, headers, timeout] = self.bind(
                    frame,
                    args,
                    ["method", "url", "body", "headers", "timeout"],
                    ctx,
                )?;
                let method = string(frame, method, "http.request's method")?;
                let body = match body {
                    None => String::new(),
                    body => string(frame, body, "http.request's body")?,
                };
                let body = Some(body).filter(|body| !body.is_empty());
                (method.to_ascii_uppercase(), url, body, headers, timeout)
            }
        };
        let url = string(frame, url, &format!("http.{name}'s url"))?;
        let headers = match headers {
            None => Vec::new(),
            Some(Val::Map(headers)) => headers
                .into_iter()
                .map(|(header, value)| match value {
                    Val::Str(value) => Ok((header, value)),
                    other => Err(frame.fault(expected("a header", "a str", &other))),
                })
                .collect::<Result<_, _>>()?,
            Some(other) => {
                let what = format!("http.{name}'s headers");
                return Err(frame.fault(expected(&what, "a Map[str]", &other)));
            }
        };
        let timeout = match timeout {
            None => HTTP_TIMEOUT,
            Some(Val::Duration(ms)) => {
                Duration::from_millis(u64::try_from(ms).map_err(|_| {
                    frame.fault(format!("http.{name}'s timeout cannot be negative"))
                })?)
            }
            Some(other) => return Err(frame.fault(expected("timeout", "a duration", &other))),
        };
        let headers = match &body {
            Some(body) => with_content_type(body, headers),
            None => headers,
        };
        let request = HttpRequest {
            method,
            url,
            headers,
            body,
            timeout,
        };
        let label = format!("{} {}", request.method, host_of(&request.url));
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Http, label.clone(), String::new());
        let started = self.seams.clock.now();
        let answer = self.seams.http.send(&request, &ctx.sandbox);
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let (status, out) = match &answer {
            Ok(response) => {
                ctx.trace
                    .relabeled(id, format!("{label} {}", response.status));
                let size = u64::try_from(response.body.len()).unwrap_or(u64::MAX);
                (NodeStatus::Ok, Some(OutSize::Bytes(size)))
            }
            Err(_) => (NodeStatus::Failed, None),
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), out, None, None, None);
        Ok(outcome(match answer {
            Ok(response) => Ok(http_response(response)),
            Err(err) => Err(CallError::new(err.to_string())),
        }))
    }

    /// `fs.write_file(path, text)` (§14.2) as its own node: `nil`, or the `fs.Error` of why
    /// `text` could not be written.
    fn fs_write_file(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [path, text] = self.bind(frame, args, ["path", "text"], ctx)?;
        let given = string(frame, path, "fs.write_file's path")?;
        let text = string(frame, text, "fs.write_file's text")?;
        let path = ctx.resolve_path(&given);
        let label = format!("write_file {given}");
        Ok(
            match self.fs_node(label, ctx, || self.seams.fs.write(&path, &text)) {
                Ok(()) => Val::Nil,
                Err(err) => {
                    let reason = write_reason(&err);
                    Val::Error(Box::new(CallError::new(reason).with("path", given)))
                }
            },
        )
    }

    /// A json getter's result (§14.10): `.ok` of a single getter's value, `nil` where the path
    /// reaches nothing, or with `list` of a list getter's values; or `.err` of the `json.Error`
    /// of why they cannot be read, whose `path` is the path as given.
    fn json_get(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        want: Want,
        list: bool,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [text, path] = self.bind(frame, args, ["text", "path"], ctx)?;
        let text = string(frame, text, "the JSON text")?;
        let path = string(frame, path, "the path")?;
        let got = if list {
            json::list(&text, &path, want).map(Val::List)
        } else {
            json::one(&text, &path, want).map(|value| value.unwrap_or(Val::Nil))
        };
        Ok(outcome(got.map_err(|message| {
            CallError::new(message).with("path", path)
        })))
    }

    /// `json.decode(text, T)`'s result (§14.10): `.ok` of the text as a value of `shape`, the
    /// shape of `T`; or `.err` of the `json.Error` of where it falls short, whose `path` is that
    /// place, `""` for the root and the text itself.
    pub(super) fn json_decode(
        &self,
        frame: &mut Frame,
        text: &ir::Expr,
        shape: &ReplyShape,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let text = self.eval(frame, text, ctx)?;
        let text = string(frame, Some(text), "the JSON text")?;
        Ok(outcome(json::decode(&text, shape).map_err(|misfit| {
            CallError::new(misfit.message).with("path", misfit.path)
        })))
    }

    /// `json.encode(value, ~indent)`'s text (§14.10): `value` written as JSON in `shape`, the
    /// shape of its type, compact or, with `indent`, two spaces per level. It cannot fail: a
    /// value that does not fit its checked shape is a fault.
    pub(super) fn json_encode(
        &self,
        frame: &mut Frame,
        value: &ir::Expr,
        indent: Option<&ir::Expr>,
        shape: &ReplyShape,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let value = self.eval(frame, value, ctx)?;
        let indent = match indent {
            Some(indent) => Some(self.eval(frame, indent, ctx)?),
            None => None,
        };
        let indent = flag(frame, indent, "json.encode's indent")?;
        json::encode(&value, shape, indent)
            .map(Val::Str)
            .map_err(|e| frame.fault(format!("json.encode: {e}")))
    }

    /// `io.print`, `io.println` or `io.eprintln` (§14.11), named `name`: its text written
    /// where the run's `$` lines write, `println`'s and `eprintln`'s with a newline. A gone
    /// stdout ends the run quietly; a gone stderr drops the line and the run goes on.
    fn io_print(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let text = match self.bind(frame, args, ["text"], ctx)? {
            [None] => String::new(),
            [text] => string(frame, text, &format!("io.{name}'s text"))?,
        };
        let (stream, text) = match name {
            "print" => (LogStream::Stdout, text),
            "println" => (LogStream::Stdout, text + "\n"),
            _ => (LogStream::Stderr, text + "\n"),
        };
        match self.seams.commands.print(stream, &text, ctx) {
            Err(_) if stream == LogStream::Stdout => Err(frame.fault("stdout is gone").quiet()),
            _ => Ok(Val::Unit),
        }
    }

    /// `os.which(name)` (§14.12): the program's path on the `PATH` a `$` line here would
    /// search, the run's `env` overlay's when it sets one, else the daemon's own; `nil` when
    /// no directory holds it, and for an empty name or one holding a `/`, which is no
    /// program name.
    fn os_which(&self, name: &str, ctx: &RunContext) -> Val {
        if name.is_empty() || name.contains('/') {
            return Val::Nil;
        }
        let path = ctx.extra_env.get("PATH").map(String::as_str);
        self.seams.host.which(name, path).map_or(Val::Nil, Val::Str)
    }

    /// A `path` call's value (§14.18): a path joined or taken apart as text, the current
    /// directory made absolute as a command's is, or the daemon's home directory. None can
    /// fail: a fault is an argument the checker rules out.
    fn path(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match name {
            "join" => {
                let [parts] = self.bind(frame, args, ["parts"], ctx)?;
                let parts = strings(frame, parts, "path.join's parts")?;
                Ok(Val::Str(path::join(&parts)))
            }
            "home" => {
                self.bind(frame, args, [], ctx)?;
                Ok(self.seams.host.home().map_or(Val::Nil, Val::Str))
            }
            _ => {
                let [p] = self.bind(frame, args, ["p"], ctx)?;
                let p = string(frame, p, &format!("path.{name}'s path"))?;
                Ok(Val::Str(match name {
                    "base" => path::base(&p),
                    "dir" => path::dir(&p),
                    "ext" => path::ext(&p),
                    _ => {
                        // Anchor where a command run here starts: a relative work dir
                        // reads against afkd's own working directory.
                        let current = std::path::absolute(&ctx.working_dir)
                            .unwrap_or_else(|_| ctx.working_dir.clone());
                        path::abs(&p, &current)
                    }
                }))
            }
        }
    }

    /// A `str` call's value (§14.19): text split, joined, trimmed, replaced, searched or
    /// changed in case. None can fail: a fault is an argument the checker rules out.
    fn str(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let text = |frame: &Frame, v, param| string(frame, v, &format!("str.{name}'s {param}"));
        let list = |items: Vec<String>| Val::List(items.into_iter().map(Val::Str).collect());
        match name {
            "join" => {
                let [xs, sep] = self.bind(frame, args, ["xs", "sep"], ctx)?;
                let xs = strings(frame, xs, "str.join's xs")?;
                Ok(Val::Str(xs.join(&text(frame, sep, "sep")?)))
            }
            "replace" => {
                let [s, old, new] = self.bind(frame, args, ["s", "old", "new"], ctx)?;
                let (s, old) = (text(frame, s, "s")?, text(frame, old, "old")?);
                Ok(Val::Str(s.replace(&old, &text(frame, new, "new")?)))
            }
            "split" | "contains" | "starts_with" | "ends_with" => {
                let second = match name {
                    "split" => "sep",
                    "contains" => "sub",
                    "starts_with" => "prefix",
                    _ => "suffix",
                };
                let [s, other] = self.bind(frame, args, ["s", second], ctx)?;
                let (s, other) = (text(frame, s, "s")?, text(frame, other, second)?);
                Ok(match name {
                    "split" => list(str::split(&s, &other)),
                    "contains" => Val::Bool(s.contains(&other)),
                    "starts_with" => Val::Bool(s.starts_with(&other)),
                    _ => Val::Bool(s.ends_with(&other)),
                })
            }
            _ => {
                let [s] = self.bind(frame, args, ["s"], ctx)?;
                let s = text(frame, s, "s")?;
                Ok(match name {
                    "lines" => list(str::lines(&s)),
                    "trim" => Val::Str(s.trim().to_owned()),
                    "lower" => Val::Str(s.to_lowercase()),
                    _ => Val::Str(s.to_uppercase()),
                })
            }
        }
    }

    /// Calls the std function `name` of namespace `ns`, or of the prelude when `ns` is
    /// `None`, that `sh`, `exec`, `len` and `delete_key` aside.
    pub(super) fn std(
        &self,
        frame: &mut Frame,
        ns: Option<&str>,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match (ns, name) {
            (Some("time"), "sleep") => self.sleep(frame, args, ctx),
            (Some("time"), "now") => {
                self.bind(frame, args, [], ctx)?;
                let mono = self.seams.clock.now();
                let wall = self.seams.unix.unix_now();
                Ok(Val::Time(Box::new(Time {
                    mono: Some(mono),
                    unix: wall.seconds,
                    text: wall.rfc3339,
                })))
            }
            (Some("time"), "since") => {
                let [t] = self.bind(frame, args, ["t"], ctx)?;
                let t = time(frame, t, "time.since's reading")?;
                let since = if let Some(mono) = t.mono {
                    ms(self.seams.clock.now().saturating_duration_since(mono))
                } else {
                    // Measure a time made from seconds on the wall clock, never below 0.
                    let wall = self.seams.unix.unix_now().seconds;
                    wall.saturating_sub(t.unix).max(0).saturating_mul(1000)
                };
                Ok(Val::Duration(since))
            }
            (Some("time"), "to_unix") => {
                let [t] = self.bind(frame, args, ["t"], ctx)?;
                Ok(Val::Int(time(frame, t, "time.to_unix's reading")?.unix))
            }
            (Some("time"), "from_unix") => {
                let [seconds] = self.bind(frame, args, ["seconds"], ctx)?;
                let seconds = match seconds {
                    Some(Val::Int(seconds)) => seconds,
                    other => {
                        let what = "time.from_unix's seconds";
                        return Err(frame.fault(expected_opt(what, "an int", other)));
                    }
                };
                if !UNIX_SECONDS.contains(&seconds) {
                    let (first, last) = UNIX_SECONDS.into_inner();
                    return Err(frame.fault(format!(
                        "time.from_unix's seconds must be {first} to {last}, not {seconds}"
                    )));
                }
                Ok(self.wall_time(None, seconds))
            }
            (Some("time"), "today") => {
                self.bind(frame, args, [], ctx)?;
                let now = self.seams.unix.unix_now().seconds;
                Ok(self.wall_time(None, self.seams.unix.start_of_day(now)))
            }
            (Some("time"), "add") => self.time_add(frame, args, ctx),
            (Some("time"), "weekday") => {
                let [t] = self.bind(frame, args, ["t"], ctx)?;
                let t = time(frame, t, "time.weekday's time")?;
                let weekday = self.seams.unix.weekday(t.unix);
                Ok(Val::Int(i64::from(weekday.index()) + 1))
            }
            (Some("time"), "format") => {
                let [t, layout] = self.bind(frame, args, ["t", "layout"], ctx)?;
                let t = time(frame, t, "time.format's time")?;
                let layout = string(frame, layout, "time.format's layout")?;
                Ok(Val::Str(self.seams.unix.format(t.unix, &layout)))
            }
            (Some("time"), "parse") => self.time_parse(frame, args, ctx),
            (Some("int"), "from_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "int.from_str's argument")?;
                Ok(parsed(parse_int(&text).map(Val::Int)))
            }
            (Some("float"), "from_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "float.from_str's argument")?;
                Ok(parsed(parse_float(&text).map(Val::Float)))
            }
            // The text `#{n}` gives.
            (Some("int"), "to_str") => match self.bind(frame, args, ["n"], ctx)? {
                [Some(n @ Val::Int(_))] => {
                    n.interp_text().map(Val::Str).map_err(|m| frame.fault(m))
                }
                [other] => Err(frame.fault(expected_opt("int.to_str's n", "an int", other))),
            },
            (Some("float"), "to_str") => match self.bind(frame, args, ["x"], ctx)? {
                [Some(x @ Val::Float(_))] => {
                    x.interp_text().map(Val::Str).map_err(|m| frame.fault(m))
                }
                [other] => Err(frame.fault(expected_opt("float.to_str's x", "a float", other))),
            },
            (Some("bool"), "from_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "bool.from_str's argument")?;
                Ok(parsed(parse_bool(&text).map(Val::Bool)))
            }
            (Some("bool"), "to_str") => match self.bind(frame, args, ["b"], ctx)? {
                [Some(b @ Val::Bool(_))] => {
                    b.interp_text().map(Val::Str).map_err(|m| frame.fault(m))
                }
                [other] => Err(frame.fault(expected_opt("bool.to_str's b", "a bool", other))),
            },
            (Some("bool"), "parse_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "bool.parse_str's argument")?;
                Ok(parse_flag(&text).map_or(Val::Nil, Val::Bool))
            }
            (Some("json"), "string") => self.json_get(frame, args, Want::String, false, ctx),
            (Some("json"), "int") => self.json_get(frame, args, Want::Int, false, ctx),
            (Some("json"), "float") => self.json_get(frame, args, Want::Float, false, ctx),
            (Some("json"), "bool") => self.json_get(frame, args, Want::Bool, false, ctx),
            (Some("json"), "strings") => self.json_get(frame, args, Want::String, true, ctx),
            (Some("json"), "ints") => self.json_get(frame, args, Want::Int, true, ctx),
            (Some("io"), "read_line") => {
                let prompt = match self.bind(frame, args, ["prompt"], ctx)? {
                    [None] => String::new(),
                    [prompt] => string(frame, prompt, "io.read_line's prompt")?,
                };
                Ok(ctx
                    .report
                    .read_line(&prompt, &ctx.stop)
                    .map_or(Val::Nil, Val::Str))
            }
            (Some("io"), "print" | "println" | "eprintln") => self.io_print(frame, name, args, ctx),
            (Some("os"), "platform") => {
                self.bind(frame, args, [], ctx)?;
                Ok(Val::Str(afkd_lang::os_platform().to_owned()))
            }
            (Some("os"), "hostname") => {
                self.bind(frame, args, [], ctx)?;
                Ok(Val::Str(self.seams.host.hostname()))
            }
            (Some("os"), "which") => {
                let [name] = self.bind(frame, args, ["name"], ctx)?;
                let name = string(frame, name, "os.which's name")?;
                Ok(self.os_which(&name, ctx))
            }
            (Some("hash"), "sha256") => {
                let [text] = self.bind(frame, args, ["text"], ctx)?;
                let text = string(frame, text, "hash.sha256's text")?;
                Ok(Val::Str(hash::sha256_text(&text)))
            }
            (Some("hash"), "sha256_file") => self.hash_sha256_file(frame, args, ctx),
            (Some("re"), "match") => {
                let [pattern, text] = self.bind(frame, args, ["pattern", "s"], ctx)?;
                let pattern = string(frame, pattern, "re.match's pattern")?;
                let text = string(frame, text, "re.match's text")?;
                Ok(matched(re::is_match(&pattern, &text).map(Val::Bool)))
            }
            (Some("re"), "find_all") => {
                let [pattern, text] = self.bind(frame, args, ["pattern", "s"], ctx)?;
                let pattern = string(frame, pattern, "re.find_all's pattern")?;
                let text = string(frame, text, "re.find_all's text")?;
                let found = re::find_all(&pattern, &text)
                    .map(|found| Val::List(found.into_iter().map(Val::Str).collect()));
                Ok(matched(found))
            }
            (Some("re"), "replace") => {
                let [pattern, text, replacement] =
                    self.bind(frame, args, ["pattern", "s", "replacement"], ctx)?;
                let pattern = string(frame, pattern, "re.replace's pattern")?;
                let text = string(frame, text, "re.replace's text")?;
                let replacement = string(frame, replacement, "re.replace's replacement")?;
                Ok(matched(
                    re::replace(&pattern, &text, &replacement).map(Val::Str),
                ))
            }
            (Some("math"), "round" | "floor" | "ceil" | "abs" | "pow" | "min" | "max" | "sum") => {
                self.math(frame, name, args, ctx)
            }
            (Some("csv"), "decode" | "decode_rows" | "encode") => self.csv(frame, name, args, ctx),
            (Some("http"), "get" | "post" | "request") => self.http(frame, name, args, ctx),
            (Some("path"), "join" | "base" | "dir" | "ext" | "abs" | "home") => {
                self.path(frame, name, args, ctx)
            }
            (
                Some("str"),
                "split" | "join" | "lines" | "trim" | "replace" | "contains" | "starts_with"
                | "ends_with" | "lower" | "upper",
            ) => self.str(frame, name, args, ctx),
            (None, "float") => match self.bind(frame, args, ["x"], ctx)? {
                [Some(Val::Int(n))] => Ok(Val::Float(Float::from_int(n))),
                [other] => Err(frame.fault(expected_opt("float's argument", "an int", other))),
            },
            (None, "int") => match self.bind(frame, args, ["x"], ctx)? {
                [Some(Val::Float(f))] => f.to_int().map(Val::Int).ok_or_else(|| {
                    frame.fault(format!("int: {f} is outside the 64-bit integer range"))
                }),
                [other] => Err(frame.fault(expected_opt("int's argument", "a float", other))),
            },
            // An enum key is its member's name at run time, as `delete_key`'s.
            (None, "has_key") => match self.bind(frame, args, ["m", "key"], ctx)? {
                [Some(Val::Map(entries)), Some(Val::Str(key))] => {
                    Ok(Val::Bool(entries.contains_key(&key)))
                }
                _ => Err(frame.fault("has_key takes a map and a key")),
            },
            (None, "contains") => match self.bind(frame, args, ["xs", "x"], ctx)? {
                [Some(Val::List(items)), Some(x)] => Ok(Val::Bool(value::contains(&items, &x))),
                _ => Err(frame.fault("contains takes a list and a value")),
            },
            (None, "sort") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(items))] => value::sorted(items)
                    .map(Val::List)
                    .map_err(|message| frame.fault(message)),
                _ => Err(frame.fault("sort takes a list")),
            },
            (None, "reverse") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(mut items))] => {
                    items.reverse();
                    Ok(Val::List(items))
                }
                _ => Err(frame.fault("reverse takes a list")),
            },
            (None, "slice") => self.slice(frame, args, ctx),
            (None, "unique") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(items))] => Ok(Val::List(value::unique(items))),
                _ => Err(frame.fault("unique takes a list")),
            },
            (None, "keys") => match self.bind(frame, args, ["m"], ctx)? {
                [Some(Val::Map(entries))] => {
                    Ok(Val::List(entries.into_keys().map(Val::Str).collect()))
                }
                _ => Err(frame.fault("keys takes a map")),
            },
            (None, "values") => match self.bind(frame, args, ["m"], ctx)? {
                [Some(Val::Map(entries))] => Ok(Val::List(entries.into_values().collect())),
                _ => Err(frame.fault("values takes a map")),
            },
            (Some("fs"), "read_file") => self.fs_read_file(frame, args, ctx),
            (Some("fs"), "write_file") => self.fs_write_file(frame, args, ctx),
            (Some("fs"), "list_dir") => self.fs_list_dir(frame, args, ctx),
            (Some("fs"), "glob") => self.fs_glob(frame, args, ctx),
            (Some("fs"), "stat") => self.fs_stat(frame, args, ctx),
            (Some("fs"), verb @ ("copy" | "move")) => self.fs_transfer(frame, verb, args, ctx),
            (Some("fs"), "append_file") => self.fs_append_file(frame, args, ctx),
            (Some("fs"), "symlink") => self.fs_symlink(frame, args, ctx),
            (Some("fs"), "is_file" | "is_dir" | "exists") => {
                let [path] = self.bind(frame, args, ["path"], ctx)?;
                let path = ctx.resolve_path(&string(frame, path, "the path")?);
                let fs = self.seams.fs;
                Ok(Val::Bool(match name {
                    "is_file" => fs.is_file(&path),
                    "is_dir" => fs.is_dir(&path),
                    _ => fs.exists(&path),
                }))
            }
            (Some("fs"), "make_dir") => {
                let [path, parents] = self.bind(frame, args, ["path", "parents"], ctx)?;
                let path = string(frame, path, "the path")?;
                let parents = flag(frame, parents, "parents")?;
                let fault = self.seams.create_dir(&path, parents, ctx);
                Ok(fs_error(path, fault))
            }
            (Some("fs"), "remove_file") => {
                let [path, force] = self.bind(frame, args, ["path", "force"], ctx)?;
                let path = string(frame, path, "the path")?;
                let force = flag(frame, force, "force")?;
                let fault = self.seams.delete_file(&path, force, ctx);
                Ok(fs_error(path, fault))
            }
            (Some("fs"), "remove_dir") => {
                let [path, recursive, force] =
                    self.bind(frame, args, ["path", "recursive", "force"], ctx)?;
                let path = string(frame, path, "the path")?;
                let recursive = flag(frame, recursive, "recursive")?;
                let force = flag(frame, force, "force")?;
                let fault = self.seams.delete_dir(&path, recursive, force, ctx);
                Ok(fs_error(path, fault))
            }
            (Some("afkd"), "start") => {
                self.service_action(frame, LifecycleAction::Start, name, args, ctx)
            }
            (Some("afkd"), "stop") => {
                self.service_action(frame, LifecycleAction::Stop, name, args, ctx)
            }
            (Some("afkd"), "restart") => {
                self.service_action(frame, LifecycleAction::Restart, name, args, ctx)
            }
            (Some("afkd"), "run") => {
                self.service_action(frame, LifecycleAction::Trigger, name, args, ctx)
            }
            (Some("afkd"), call @ ("reload" | "quit")) => {
                let [daemon] = self.bind(frame, args, ["daemon"], ctx)?;
                let label = format!("afkd.{call}");
                let fault = match daemon_arg(frame, daemon)? {
                    Some(daemon) => {
                        let request = match call {
                            "reload" => DaemonRequest::Reload,
                            _ => DaemonRequest::Quit,
                        };
                        daemon
                            .target(&label)
                            .and_then(|target| {
                                let node = (NodeKind::Lifecycle, label, String::new());
                                self.over_endpoint(node, target, &request, ctx)
                            })
                            .err()
                    }
                    None if call == "reload" => Interpreter::reload(ctx),
                    None => Interpreter::quit(ctx),
                };
                Ok(fault.map_or(Val::Nil, |fault| daemon_error("", fault)))
            }
            (Some("afkd"), "set_capacity") => {
                let [queue, capacity, daemon] =
                    self.bind(frame, args, ["q", "capacity", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let capacity = match capacity {
                    Some(Val::Int(capacity)) => capacity,
                    other => return Err(frame.fault(expected_opt("capacity", "an int", other))),
                };
                let daemon = daemon_arg(frame, daemon)?;
                Ok(self.set_capacity(&queue, capacity, daemon.as_ref(), ctx))
            }
            (Some("afkd"), "get_capacity") => {
                let [queue, daemon] = self.bind(frame, args, ["q", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let daemon = daemon_arg(frame, daemon)?;
                Ok(self.get_capacity(&queue, daemon.as_ref(), ctx))
            }
            (Some("afkd"), "reset_capacity") => {
                let [queue, daemon] = self.bind(frame, args, ["q", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let daemon = daemon_arg(frame, daemon)?;
                match endpoint("afkd.reset_capacity", daemon.as_ref(), ctx) {
                    Ok(None) => {}
                    Ok(Some(target)) => {
                        let request = DaemonRequest::ResetCapacity(queue.clone());
                        let node = lane_node(&queue, "declared capacity".to_owned());
                        let reply = self.over_endpoint(node, target, &request, ctx);
                        return Ok(reply
                            .err()
                            .map_or(Val::Nil, |error| daemon_error("", error)));
                    }
                    Err(error) => return Ok(daemon_error("", error)),
                }
                Ok(if let Some(declared) = self.declared_lane(&queue) {
                    let capacity = i64::try_from(declared.capacity).unwrap_or(i64::MAX);
                    self.set_capacity(&declared.name, capacity, None, ctx)
                } else {
                    let error = format!("no queue {queue} is declared");
                    daemon_error("", error)
                })
            }
            (Some("afkd"), "connect") => {
                let [endpoint, password] = self.bind(frame, args, ["endpoint", "password"], ctx)?;
                let endpoint = string(frame, endpoint, "the endpoint")?;
                let password = match password {
                    None | Some(Val::Nil) => None,
                    Some(Val::Str(password)) => Some(password),
                    Some(other) => {
                        return Err(frame.fault(expected("the password", "a str or nil", &other)))
                    }
                };
                Ok(Val::Daemon(Box::new(Daemon::new(endpoint, password))))
            }
            (Some("git"), name) if name != "worktree" => self.git(frame, name, args, ctx),
            (Some(kind @ ("claude" | "codex")), "session") => {
                let [agent, key] = self.bind(frame, args, ["agent", "key"], ctx)?;
                let (agent, made) = match agent {
                    Some(Val::Made(made)) => (made.agent.name.clone(), Some(made)),
                    agent => (def(frame, agent, DefKind::Agent)?, None),
                };
                let key = match key {
                    None | Some(Val::Nil) => {
                        format!("{}/session-{}", ctx.run_token.as_str(), ctx.next_session())
                    }
                    Some(Val::Str(key)) if key.is_empty() => {
                        return Err(frame.fault(format!("{kind}.session: the key is empty")))
                    }
                    Some(Val::Str(key)) => key,
                    Some(other) => return Err(frame.fault(expected("the key", "a str", &other))),
                };
                Ok(Val::Session(Box::new(Session { agent, key, made })))
            }
            // The withables are values only `with` takes, which reads them itself.
            (None, "sandbox" | "queue") | (Some("git"), "worktree") | (Some("env"), "vars") => {
                Err(frame.fault("an afkd.Scope is only valid directly after with (lang-v2 §15.1)"))
            }
            (ns, name) => Err(cannot_run_yet(frame, ns, name)),
        }
    }

    /// `time.sleep(d)` (§14.8), which a stop ends early.
    fn sleep(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [dur] = self.bind(frame, args, ["d"], ctx)?;
        let dur = match dur {
            Some(Val::Duration(ms)) => Duration::from_millis(
                u64::try_from(ms)
                    .map_err(|_| frame.fault("time.sleep's duration cannot be negative"))?,
            ),
            other => {
                return Err(frame.fault(expected_opt("time.sleep's duration", "a duration", other)))
            }
        };
        self.seams.sleep_for(dur, ctx);
        Ok(Val::Unit)
    }

    /// `time.add(t, d)` (§14.8): `t` moved by `d`, its wall reading by `d`'s whole seconds,
    /// rounded down, and its monotonic one, when it holds one, by `d` exactly. A monotonic
    /// reading moved past what the clock holds is dropped, and a wall reading moved out of
    /// [`UNIX_SECONDS`] fails the run.
    fn time_add(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [t, d] = self.bind(frame, args, ["t", "d"], ctx)?;
        let t = time(frame, t, "time.add's time")?;
        let d = match d {
            Some(Val::Duration(ms)) => ms,
            other => {
                return Err(frame.fault(expected_opt("time.add's duration", "a duration", other)))
            }
        };
        let moved = i128::from(t.unix) + i128::from(d.div_euclid(1000));
        let Some(unix) = i64::try_from(moved)
            .ok()
            .filter(|unix| UNIX_SECONDS.contains(unix))
        else {
            let (first, last) = UNIX_SECONDS.into_inner();
            return Err(frame.fault(format!(
                "time.add's result must be {first} to {last} seconds, not {moved}"
            )));
        };
        let step = Duration::from_millis(d.unsigned_abs());
        let mono = t.mono.and_then(|mono| {
            if d < 0 {
                mono.checked_sub(step)
            } else {
                mono.checked_add(step)
            }
        });
        Ok(self.wall_time(mono, unix))
    }

    /// `time.parse(text, layout)`'s result (§14.8): `.ok` of the time `text`, trimmed of the
    /// whitespace around it, names when read by `layout`; or `.err` of the `time.Error` of why
    /// it names none, which quotes the text as it was given.
    fn time_parse(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [text, layout] = self.bind(frame, args, ["text", "layout"], ctx)?;
        let text = string(frame, text, "time.parse's text")?;
        let layout = string(frame, layout, "time.parse's layout")?;
        Ok(outcome(match self.seams.unix.parse(text.trim(), &layout) {
            Ok(seconds) => Ok(self.wall_time(None, seconds)),
            Err(reason) => Err(CallError::new(format!(
                "cannot read {text:?} as {layout:?}: {reason}"
            ))),
        }))
    }

    /// The `time.Time` at second `seconds`, which lies in [`UNIX_SECONDS`], its monotonic
    /// reading `mono`.
    pub(super) fn wall_time(&self, mono: Option<Instant>, seconds: i64) -> Val {
        let wall = self.seams.unix.at(seconds);
        Val::Time(Box::new(Time {
            mono,
            unix: wall.seconds,
            text: wall.rfc3339,
        }))
    }

    /// `afkd.<verb>(s, ~wait = nil, ~timeout = 10m, ~daemon = nil)` (§14.3): the lifecycle
    /// send as a `Lifecycle` node, or, on the running service, the action deferred until the
    /// code ends. `s` is the service's name, or `self`. A call with a `daemon` goes to that
    /// daemon, and a script, which has no supervisor, goes to its own: the daemon reached
    /// judges the name.
    fn service_action(
        &self,
        frame: &mut Frame,
        action: LifecycleAction,
        verb: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [service, wait, timeout, daemon] =
            self.bind(frame, args, ["s", "wait", "timeout", "daemon"], ctx)?;
        let daemon = daemon_arg(frame, daemon)?;
        let name = match service {
            Some(Val::Str(name)) => name,
            // `self`.
            service => def(frame, service, DefKind::Service)?,
        };
        let wait = match wait {
            None | Some(Val::Nil) => None,
            Some(Val::Bool(wait)) => Some(wait),
            Some(other) => return Err(frame.fault(expected("wait", "a bool or nil", &other))),
        };
        let timeout = match timeout {
            None => WAIT_TIMEOUT,
            Some(Val::Duration(ms)) => {
                Duration::from_millis(u64::try_from(ms).map_err(|_| {
                    frame.fault(format!("afkd.{verb}'s timeout cannot be negative"))
                })?)
            }
            Some(other) => return Err(frame.fault(expected("timeout", "a duration", &other))),
        };
        let call = format!("afkd.{verb}");
        let label = format!("{call} {name}");
        // Another daemon's service is never the running one.
        if daemon.is_none() && targets_self(ctx, &name) {
            if wait == Some(true) {
                return Err(frame.fault(format!("afkd.{verb} cannot wait on the running service")));
            }
            let id = ctx.trace.opened(
                ctx.trace_node,
                NodeKind::Lifecycle,
                label,
                "deferred".to_owned(),
            );
            ctx.trace
                .closed(id, NodeStatus::Ok, 0, None, None, None, None);
            // Named by its family base, the action reaches every copy; as itself,
            // this copy alone.
            let family = ctx.service.as_deref() != Some(name.as_str());
            lock(&self.deferred).push(SelfAction {
                command: control_of(action, name),
                family,
            });
            return Ok(Val::Nil);
        }
        match endpoint(&call, daemon.as_ref(), ctx) {
            Ok(None) => {}
            Ok(Some(target)) => {
                let request = DaemonRequest::Lifecycle {
                    action,
                    service: name.clone(),
                    // Never the running service, so it waits unless told not to.
                    wait: wait != Some(false),
                    timeout,
                };
                let node = (NodeKind::Lifecycle, label, String::new());
                let reply = self.over_endpoint(node, target, &request, ctx);
                return Ok(reply
                    .err()
                    .map_or(Val::Nil, |error| daemon_error(&name, error)));
            }
            Err(error) => return Ok(daemon_error(&name, error)),
        }
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Lifecycle, label, String::new());
        let started = self.seams.clock.now();
        let outcome = self
            .seams
            .lifecycle(action, &name, wait, timeout, &ctx.with_node(id));
        Ok(self.closed_lifecycle(id, started, &name, outcome_error(outcome, timeout), ctx))
    }

    /// Closes the `Lifecycle` node `id` opened at `started`, failed when the call returns
    /// `error`, and returns the call's value: `nil`, or the `afkd.Daemon_Error` naming `name`.
    fn closed_lifecycle(
        &self,
        id: u64,
        started: Instant,
        name: &str,
        error: Option<String>,
        ctx: &RunContext,
    ) -> Val {
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = if error.is_some() {
            NodeStatus::Failed
        } else {
            NodeStatus::Ok
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), None, None, None, None);
        error.map_or(Val::Nil, |error| daemon_error(name, error))
    }

    /// `afkd.get_capacity(q)`'s result (§14.4): `.ok` of `queue`'s capacity as it is now, the
    /// declared one or the one last set on its lane; or `.err` of an `afkd.Daemon_Error` when no
    /// lane of that name is declared. Without the daemon's lanes nothing can have changed a
    /// lane, so the declared capacity is the one it has. A script, or a call with a
    /// `daemon`, asks that daemon.
    fn get_capacity(&self, queue: &str, daemon: Option<&Daemon>, ctx: &RunContext) -> Val {
        let request = DaemonRequest::GetCapacity(queue.to_owned());
        let reply = match endpoint(request.call_name(), daemon, ctx) {
            Ok(None) => None,
            Ok(Some(target)) => {
                let node = lane_node(queue, "read".to_owned());
                let reply = self.over_endpoint(node, target, &request, ctx);
                Some(reply.and_then(|capacity| {
                    capacity.ok_or_else(|| {
                        format!("{}: the daemon read no capacity", request.call_name())
                    })
                }))
            }
            Err(error) => Some(Err(error)),
        };
        if let Some(reply) = reply {
            return match reply {
                Ok(capacity) => Val::Ok(Box::new(Val::Int(capacity))),
                Err(error) => Val::Err(Box::new(daemon_error("", error))),
            };
        }
        let Some(declared) = self.declared_lane(queue) else {
            let error = format!("no queue {queue} is declared");
            return Val::Err(Box::new(daemon_error("", error)));
        };
        let places = self
            .seams
            .lanes
            .and_then(|lanes| lanes.existing(&declared.name))
            .map_or(declared.capacity, |slot| slot.capacity());
        let capacity = i64::try_from(places).unwrap_or(i64::MAX);
        Val::Ok(Box::new(Val::Int(capacity)))
    }

    /// Sets `queue`'s capacity to `capacity`, or returns an `afkd.Daemon_Error` outside
    /// `0..=MAX_QUEUE_CAPACITY` (§14.4). A script, or a call with a `daemon`, asks that daemon.
    fn set_capacity(
        &self,
        queue: &str,
        capacity: i64,
        daemon: Option<&Daemon>,
        ctx: &RunContext,
    ) -> Val {
        let Some(places) = usize::try_from(capacity)
            .ok()
            .filter(|&n| n <= MAX_QUEUE_CAPACITY)
        else {
            let error = format!("capacity must be 0 to {MAX_QUEUE_CAPACITY}, not {capacity}");
            return daemon_error("", error);
        };
        let request = DaemonRequest::SetCapacity {
            queue: queue.to_owned(),
            capacity,
        };
        match endpoint(request.call_name(), daemon, ctx) {
            Ok(None) => {}
            Ok(Some(target)) => {
                let node = lane_node(queue, format!("capacity {capacity}"));
                let reply = self.over_endpoint(node, target, &request, ctx);
                return reply
                    .err()
                    .map_or(Val::Nil, |error| daemon_error("", error));
            }
            Err(error) => return daemon_error("", error),
        }
        let queue = self
            .declared_lane(queue)
            .map_or(queue, |declared| &declared.name);
        self.seams.set_queue_capacity(queue, places, ctx);
        Val::Nil
    }

    /// Serves `request` on the daemon `target` names through the run's reporter, as the
    /// `Lifecycle` node `node`, whose label names the endpoint of another daemon: `afkd.stop
    /// develop at orion:8788`.
    fn over_endpoint(
        &self,
        node: (NodeKind, String, String),
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        ctx: &RunContext,
    ) -> DaemonReply {
        let (kind, label, detail) = node;
        let label = match target {
            DaemonTarget::Local => label,
            DaemonTarget::Remote { addr, .. } => format!("{label} at {addr}"),
        };
        self.seams
            .daemon_call((kind, label, detail), target, request, ctx)
    }

    /// The declared lane `written` names, matched as `afkd queue` matches one, case aside,
    /// as the load check matched it.
    fn declared_lane(&self, written: &str) -> Option<&Queue> {
        let written = fold_name(written);
        self.seams
            .queues
            .iter()
            .find(|queue| fold_name(&queue.name) == written)
    }
}

/// `cmd` run in the current directory, captured, bounded at 10m: `sh`'s defaults.
pub(super) fn captured(cmd: String) -> ShellRequest {
    ShellRequest {
        cmd: cmd.into(),
        cwd: None,
        timeout: bound(None, false),
        capture: true,
        detached: false,
    }
}

/// How long a command may run: the `timeout` written, else [`SH_TIMEOUT`]; none for a
/// detached one, which is never awaited (§14.1). The one place the default applies, for
/// `sh`, both `$` forms and `git.*`.
pub(super) fn bound(written: Option<Duration>, detached: bool) -> Option<Duration> {
    (!detached).then(|| written.unwrap_or(SH_TIMEOUT))
}

/// An `http.Response` (§14.17): a map of its status, headers and body, as a struct is at run
/// time.
fn http_response(response: HttpResponse) -> Val {
    let headers = response
        .headers
        .into_iter()
        .map(|(name, value)| (name, Val::Str(value)))
        .collect();
    record([
        ("status", Val::Int(i64::from(response.status))),
        ("headers", Val::Map(headers)),
        ("body", Val::Str(response.body)),
    ])
}

/// What an `fs` call on `path`, as the call was given it, returns: `nil`, or the
/// `fs.Error` of its leaf's `fault`.
fn fs_error(path: String, fault: Option<String>) -> Val {
    match fault {
        None => Val::Nil,
        Some(fault) => Val::Error(Box::new(CallError::new(fault).with("path", path))),
    }
}

/// A daemon call's `daemon`: the daemon it names, or `None` for the local one.
fn daemon_arg(frame: &Frame, daemon: Option<Val>) -> Result<Option<Daemon>, Fault> {
    match daemon {
        None | Some(Val::Nil) => Ok(None),
        Some(Val::Daemon(daemon)) => Ok(Some(*daemon)),
        Some(other) => Err(frame.fault(expected("daemon", "an afkd.Daemon or nil", &other))),
    }
}

/// Where the daemon call `call` (`afkd.stop`) made with `daemon` goes: `Ok(None)` in
/// process, a daemon's own run's call with no `daemon`; else the endpoint of `daemon`, or
/// with none the local daemon's socket, which a script reaches its daemon by. `Err` is the
/// call's error message when `daemon`'s endpoint is not a `host[:port]`.
fn endpoint<'d>(
    call: &str,
    daemon: Option<&'d Daemon>,
    ctx: &RunContext,
) -> Result<Option<DaemonTarget<'d>>, String> {
    match daemon {
        Some(daemon) => daemon.target(call).map(Some),
        None if ctx.control.is_attached() => Ok(None),
        None => Ok(Some(DaemonTarget::Local)),
    }
}

/// The `Lifecycle` node a lane call opens on `queue`, with `detail`, as
/// `Interpreter::set_queue_capacity`'s.
fn lane_node(queue: &str, detail: String) -> (NodeKind, String, String) {
    (NodeKind::Lifecycle, format!("afkd_queue {queue}"), detail)
}

/// The `afkd.Daemon_Error` message of how a lifecycle send's wait ended, `None` for the outcomes
/// that return `nil`: a bounded wait that ran out, or a quitting daemon refusing to start
/// work.
fn outcome_error(outcome: Option<LifecycleOutcome>, timeout: Duration) -> Option<String> {
    match outcome {
        Some(LifecycleOutcome::TimedOut) => Some(format!("timed out after {}", spelled(timeout))),
        Some(LifecycleOutcome::Refused) => Some(QUIT_REFUSAL.to_owned()),
        _ => None,
    }
}

/// An `afkd.Daemon_Error` naming `service` (empty for a call on no service), whose `message`
/// is `message`.
fn daemon_error(service: &str, message: String) -> Val {
    Val::Error(Box::new(
        CallError::new(message).with("service", service.to_owned()),
    ))
}

/// Why a file could not be read, in the language's words: `no such file`, `permission
/// denied`, `is a directory`, `not UTF-8 text`, else the host's own text.
pub(super) fn read_reason(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "no such file".to_owned(),
        io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        io::ErrorKind::IsADirectory => "is a directory".to_owned(),
        io::ErrorKind::InvalidData => "not UTF-8 text".to_owned(),
        _ => err.to_string(),
    }
}

/// Why a file could not be written, in the language's words: `no such directory` (the
/// file itself need not exist, so only its parent can be missing), `permission denied`,
/// `is a directory`, else the host's own text.
pub(super) fn write_reason(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "no such directory".to_owned(),
        io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        io::ErrorKind::IsADirectory => "is a directory".to_owned(),
        _ => err.to_string(),
    }
}

/// A `from_str`'s `message` for text that is not a number (§14.9).
const NOT_A_NUMBER: &str = "not a number";

/// A `from_str`'s `message` for a number outside what its type holds (§14.9).
const OUT_OF_RANGE: &str = "out of range";

/// A `from_str`'s `message` for text that is not a bool (§14.9).
const NOT_A_BOOL: &str = "not a bool";

/// The words `bool.parse_str` reads as `true`, in lower case (§14.9).
const FLAG_TRUE: [&str; 6] = ["true", "t", "yes", "y", "on", "1"];

/// The words `bool.parse_str` reads as `false`, in lower case (§14.9).
const FLAG_FALSE: [&str; 6] = ["false", "f", "no", "n", "off", "0"];

/// A parse's result (§14.9): `.ok` of the value, or `.err` of an `int.Error`, a `float.Error`
/// or a `bool.Error` whose `message` is the bare reason.
fn parsed(value: Result<Val, &'static str>) -> Val {
    outcome(value.map_err(|reason| CallError::new(reason.to_owned())))
}

/// An `re` call's result (§14.14): `.ok` of its value, or `.err` of an `re.Error` whose `message`
/// says why the pattern is invalid.
fn matched(value: Result<Val, String>) -> Val {
    outcome(value.map_err(CallError::new))
}

/// `int.from_str(s)` (§14.9): `s`, whitespace trimmed, as one decimal int with an
/// optional sign and `_` between digits; [`NOT_A_NUMBER`] when it is anything else, and
/// [`OUT_OF_RANGE`] when it is outside the 64-bit range.
fn parse_int(text: &str) -> Result<i64, &'static str> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || digit_run(digits.as_bytes()) != digits.len() {
        return Err(NOT_A_NUMBER);
    }
    let sign = &text[..text.len() - digits.len()];
    // The grammar holds, so the only refusal left is the range.
    format!("{sign}{}", digits.replace('_', ""))
        .parse()
        .map_err(|_| OUT_OF_RANGE)
}

/// `float.from_str(s)` (§14.9): `s`, whitespace trimmed, as one decimal float with
/// an optional sign, digits on at least one side of an optional `.`, and an optional
/// exponent; [`NOT_A_NUMBER`] when it is anything else, and [`OUT_OF_RANGE`] when it is
/// too large for a double. One too small to hold is `0.0`. The grammar is checked here,
/// so the std parser, which would also read `inf` and `nan`, only converts.
fn parse_float(text: &str) -> Result<Float, &'static str> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let sign = |at: usize| usize::from(matches!(bytes.get(at), Some(b'+' | b'-')));
    let mut at = sign(0);
    let whole = digit_run(&bytes[at..]);
    at += whole;
    let mut fraction = 0;
    if bytes.get(at) == Some(&b'.') {
        fraction = digit_run(&bytes[at + 1..]);
        at += 1 + fraction;
    }
    if whole + fraction == 0 {
        return Err(NOT_A_NUMBER);
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        at += sign(at);
        let exponent = digit_run(&bytes[at..]);
        if exponent == 0 {
            return Err(NOT_A_NUMBER);
        }
        at += exponent;
    }
    if at != bytes.len() {
        return Err(NOT_A_NUMBER);
    }
    let value = text.replace('_', "").parse().map_err(|_| NOT_A_NUMBER)?;
    // Past the largest double the std parser gives an infinity, which no float holds.
    Float::new(value).ok_or(OUT_OF_RANGE)
}

/// `bool.from_str(s)` (§14.9): `s`, whitespace trimmed, as `true` or `false`, spelled as the
/// literals are; [`NOT_A_BOOL`] when it is anything else.
fn parse_bool(text: &str) -> Result<bool, &'static str> {
    match text.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(NOT_A_BOOL),
    }
}

/// `bool.parse_str(s)` (§14.9): `s`, whitespace trimmed, as one of the [`FLAG_TRUE`] or
/// [`FLAG_FALSE`] words in any ASCII case; `None` when it is none of them.
fn parse_flag(text: &str) -> Option<bool> {
    let text = text.trim();
    let is = |words: [&str; 6]| words.iter().any(|w| w.eq_ignore_ascii_case(text));
    if is(FLAG_TRUE) {
        Some(true)
    } else if is(FLAG_FALSE) {
        Some(false)
    } else {
        None
    }
}

/// The length of the longest start of `bytes` that is ASCII digits with single `_`s
/// between them, as a number literal's are; `0` when it starts with no digit. A `_` not
/// followed by a digit is left unread.
fn digit_run(bytes: &[u8]) -> usize {
    let mut len = 0;
    while let Some(&byte) = bytes.get(len) {
        if byte.is_ascii_digit() {
            len += 1;
        } else if byte == b'_' && len > 0 && bytes.get(len + 1).is_some_and(u8::is_ascii_digit) {
            len += 2;
        } else {
            break;
        }
    }
    len
}

/// A string argument, which the checker requires.
pub(super) fn string(frame: &Frame, value: Option<Val>, what: &str) -> Result<String, Fault> {
    match value {
        Some(Val::Str(text)) => Ok(text),
        other => Err(frame.fault(expected_opt(what, "a str", other))),
    }
}

/// A `time.Time` argument (§14.8).
fn time(frame: &Frame, value: Option<Val>, what: &str) -> Result<Box<Time>, Fault> {
    match value {
        Some(Val::Time(time)) => Ok(time),
        other => Err(frame.fault(expected_opt(what, "a time.Time", other))),
    }
}

/// A float argument.
fn float(frame: &Frame, value: Option<Val>, what: &str) -> Result<Float, Fault> {
    match value {
        Some(Val::Float(x)) => Ok(x),
        other => Err(frame.fault(expected_opt(what, "a float", other))),
    }
}

/// A `List[int]` or `List[float]` argument: its items, each checked to be a number, so no
/// `+` or `<` over them reaches another kind of value.
fn numbers(frame: &Frame, value: Option<Val>, what: &str) -> Result<Vec<Val>, Fault> {
    match value {
        Some(Val::List(items)) => {
            match items
                .iter()
                .find(|item| !matches!(item, Val::Int(_) | Val::Float(_)))
            {
                Some(item) => Err(frame.fault(expected(
                    &format!("an item of {what}"),
                    "an int or a float",
                    item,
                ))),
                None => Ok(items),
            }
        }
        other => Err(frame.fault(expected_opt(what, "a list", other))),
    }
}

/// A `List[List[str]]` argument: its rows of fields, each checked to be a string.
fn string_rows(frame: &Frame, value: Option<Val>, what: &str) -> Result<Vec<Vec<String>>, Fault> {
    let Some(Val::List(rows)) = value else {
        return Err(frame.fault(expected_opt(what, "a list", value)));
    };
    rows.into_iter()
        .map(|row| match row {
            Val::List(fields) => fields
                .into_iter()
                .map(|field| match field {
                    Val::Str(text) => Ok(text),
                    other => {
                        Err(frame.fault(expected(&format!("a field of {what}"), "a str", &other)))
                    }
                })
                .collect(),
            other => Err(frame.fault(expected(&format!("a row of {what}"), "a list", &other))),
        })
        .collect()
}

/// A `List[str]` argument: its items, each checked to be a string.
pub(super) fn strings(frame: &Frame, value: Option<Val>, what: &str) -> Result<Vec<String>, Fault> {
    let Some(Val::List(items)) = value else {
        return Err(frame.fault(expected_opt(what, "a list", value)));
    };
    items
        .into_iter()
        .map(|item| match item {
            Val::Str(text) => Ok(text),
            other => Err(frame.fault(expected(&format!("an item of {what}"), "a str", &other))),
        })
        .collect()
}

/// A named-only bool argument, `false` when left out.
pub(super) fn flag(frame: &Frame, value: Option<Val>, what: &str) -> Result<bool, Fault> {
    match value {
        None => Ok(false),
        Some(Val::Bool(on)) => Ok(on),
        Some(other) => Err(frame.fault(expected(what, "a bool", &other))),
    }
}

/// The identity of a definition argument of kind `kind`.
pub(super) fn def(frame: &Frame, value: Option<Val>, kind: DefKind) -> Result<String, Fault> {
    match value {
        Some(Val::Def(DefRef {
            kind: found,
            identity,
        })) if found == kind => Ok(identity),
        other => {
            let article = format!("a {}", kind.as_str());
            Err(frame.fault(expected_opt("the argument", &article, other)))
        }
    }
}

/// [`expected`] of an argument that may be missing, which the checker rules out.
fn expected_opt(what: &str, kind: &str, got: Option<Val>) -> String {
    match got {
        Some(got) => expected(what, kind, &got),
        None => format!("{what} is missing"),
    }
}

/// The fault of a call to std function `name` of namespace `ns`, or of the prelude when `ns` is
/// `None`, that the interpreter does not run.
pub(super) fn cannot_run_yet(frame: &Frame, ns: Option<&str>, name: &str) -> Fault {
    let (qualified, section) = match ns {
        None => (name.to_owned(), "14.1"),
        Some(ns) => (format!("{ns}.{name}"), std_section(ns, name)),
    };
    frame.fault(format!("`{qualified}` cannot run yet (lang-v2 §{section})"))
}

/// The section of lang-v2 std function `ns.name` is specified in.
fn std_section(ns: &str, name: &str) -> &'static str {
    match (ns, name) {
        ("fs", _) => "14.2",
        ("afkd", "start" | "stop" | "restart" | "run") => "14.3",
        ("afkd", _) => "14.4",
        ("git", _) => "14.5",
        ("env", _) => "14.6",
        ("time", _) => "14.8",
        ("int" | "float" | "bool", _) => "14.9",
        ("json", _) => "14.10",
        ("io", _) => "14.11",
        ("os", _) => "14.12",
        ("hash", _) => "14.13",
        ("re", _) => "14.14",
        ("math", _) => "14.15",
        ("csv", _) => "14.16",
        ("http", _) => "14.17",
        ("path", _) => "14.18",
        ("str", _) => "14.19",
        _ => "14",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each io failure as `fs.read_file` and `fs.write_file` name it: (kind, read reason,
    /// write reason). A missing path is a missing file to a read but a missing directory to
    /// a write, and an unknown error keeps its own text.
    #[test]
    fn read_and_write_reasons_name_each_failure() {
        let rows = [
            (
                io::Error::from(io::ErrorKind::NotFound),
                "no such file",
                "no such directory",
            ),
            (
                io::Error::from(io::ErrorKind::PermissionDenied),
                "permission denied",
                "permission denied",
            ),
            (
                io::Error::from(io::ErrorKind::IsADirectory),
                "is a directory",
                "is a directory",
            ),
            (
                io::Error::from(io::ErrorKind::InvalidData),
                "not UTF-8 text",
                "invalid data",
            ),
            (
                io::Error::other("disk on fire"),
                "disk on fire",
                "disk on fire",
            ),
        ];
        for (err, read, write) in rows {
            assert_eq!(
                (read_reason(&err), write_reason(&err)),
                (read.to_owned(), write.to_owned()),
                "{err:?}"
            );
        }
    }

    /// `int.from_str`: a trimmed whole number in range reads; anything but one
    /// number is not a number, and a number past `i64` is out of range.
    #[test]
    fn parse_int_reads_one_trimmed_whole_number() {
        let mut rows: Vec<(&str, Result<i64, &str>)> = vec![
            (" 42\n", Ok(42)),
            ("\t-7\r\n", Ok(-7)),
            ("\u{a0}5\u{3000}", Ok(5)),
            ("+5", Ok(5)),
            ("-0", Ok(0)),
            ("007", Ok(7)),
            ("1_000_000", Ok(1_000_000)),
            ("9223372036854775807", Ok(i64::MAX)),
            ("-9223372036854775808", Ok(i64::MIN)),
        ];
        for text in [
            "",
            "   \n",
            "42abc",
            "abc",
            "4 2",
            "- 1",
            "+",
            "-",
            "+-1",
            "--1",
            "_1",
            "1_",
            "1__0",
            "1.5",
            "1e3",
            "0x10",
            "４２",
            "٤٢",
            "42\0",
            "日本 42",
            "42\n43",
        ] {
            rows.push((text, Err(NOT_A_NUMBER)));
        }
        for text in [
            "9223372036854775808",
            "-9223372036854775809",
            "99999999999999999999",
            " 99_999_999_999_999_999_999\n",
        ] {
            rows.push((text, Err(OUT_OF_RANGE)));
        }
        for (text, expected) in rows {
            assert_eq!(parse_int(text), expected, "{text:?}");
        }
    }

    /// `float.from_str`: a trimmed finite number reads (`-0.0` keeps its sign); a
    /// non-finite spelling or a non-number is not a number, and one past `f64` is out of
    /// range.
    #[test]
    fn parse_float_reads_one_trimmed_finite_number() {
        let mut rows: Vec<(&str, Result<f64, &str>)> = vec![
            ("1.5", Ok(1.5)),
            (".5", Ok(0.5)),
            ("1e3", Ok(1000.0)),
            ("1E3", Ok(1000.0)),
            ("-2.5e-3", Ok(-0.0025)),
            ("+0.25", Ok(0.25)),
            ("42", Ok(42.0)),
            ("1.", Ok(1.0)),
            (" 0.75\n", Ok(0.75)),
            ("\u{a0}3.25\r\n", Ok(3.25)),
            ("1_000.5", Ok(1000.5)),
            ("1e1_0", Ok(1e10)),
            ("1e-400", Ok(0.0)),
        ];
        for text in [
            "",
            " \t ",
            "nan",
            "NaN",
            "inf",
            "-inf",
            "infinity",
            "Infinity",
            ".",
            "-.",
            "e3",
            "1e",
            "1e+",
            "1.5.2",
            "1,5",
            "0x1p3",
            "0x10",
            "1.5abc",
            "1 .5",
            "_1.5",
            "1_.5",
            "1._5",
            "1.5_",
            "1e_3",
            "1e3_",
            "1.5e3.5",
            "１.５",
            "日本 4.2",
        ] {
            rows.push((text, Err(NOT_A_NUMBER)));
        }
        for text in ["1e309", "-1e309", " 1_0e308\n"] {
            rows.push((text, Err(OUT_OF_RANGE)));
        }
        for (text, expected) in rows {
            assert_eq!(parse_float(text).map(Float::get), expected, "{text:?}");
        }
        let negative_zero = parse_float("-0.0").unwrap();
        assert!(negative_zero.get().is_sign_negative());
        assert_eq!(negative_zero.to_string(), "-0.0");
    }

    #[test]
    fn parse_int_and_parse_float_agree_with_the_literal_lexer() {
        // One datum, two parsers: every unsigned spelling a literal can take reads the
        // same through `from_str` as through the lexer, and one the lexer refuses is an error.
        use afkd_lang::{lex, TokenKind};
        let largest = format!("{}.0", f64::MAX);
        let too_large = format!("1{}.0", "0".repeat(309));
        let spellings = [
            "0",
            "007",
            "1_000",
            "1__0",
            "_1",
            "1_",
            "9223372036854775807",
            "9223372036854775808",
            "0.5",
            "1_250.50",
            "1_.0",
            "1._5",
            "1.0_",
            "3.0",
            &largest,
            &too_large,
        ];
        for text in spellings {
            let lexed = lex(text);
            let token = match (lexed.tokens.as_slice(), lexed.diagnostics.is_empty()) {
                ([token, eof], true) if eof.kind == TokenKind::Eof => Some(&token.kind),
                _ => None,
            };
            let (int, float) = match token {
                Some(TokenKind::Int(n)) => (Some(*n), Some(Float::from_int(*n))),
                Some(TokenKind::Float(f)) => (None, Some(*f)),
                // An int past the 64-bit range is still a float's spelling: 2^63, the
                // double `i64::MAX` rounds to.
                _ if text == "9223372036854775808" => (None, Some(Float::from_int(i64::MAX))),
                _ => (None, None),
            };
            assert_eq!(parse_int(text).ok(), int, "{text:?}");
            assert_eq!(parse_float(text).ok(), float, "{text:?}");
        }
    }

    /// `bool.from_str`: only `true` and `false`, trimmed, read; any other text, a
    /// capitalised literal or a flag word among them, is not a bool.
    #[test]
    fn parse_bool_reads_only_the_literals_trimmed() {
        let rows: [(&str, Result<bool, &str>); 14] = [
            ("true", Ok(true)),
            ("false", Ok(false)),
            (" false\n", Ok(false)),
            ("\ttrue\r\n", Ok(true)),
            ("True", Err(NOT_A_BOOL)),
            ("TRUE", Err(NOT_A_BOOL)),
            ("1", Err(NOT_A_BOOL)),
            ("0", Err(NOT_A_BOOL)),
            ("yes", Err(NOT_A_BOOL)),
            ("", Err(NOT_A_BOOL)),
            (" \n", Err(NOT_A_BOOL)),
            ("true false", Err(NOT_A_BOOL)),
            ("ｔｒｕｅ", Err(NOT_A_BOOL)),
            ("真", Err(NOT_A_BOOL)),
        ];
        for (text, want) in rows {
            assert_eq!(parse_bool(text), want, "{text:?}");
        }
    }

    /// `bool.parse_str`: each flag word reads in lower, upper and mixed case, trimmed; any
    /// other text, a non-ASCII lookalike among them, is `None`.
    #[test]
    fn parse_flag_reads_each_word_in_any_ascii_case() {
        let alternating = |word: &str| -> String {
            word.chars()
                .enumerate()
                .map(|(i, c)| {
                    if i % 2 == 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect()
        };
        for (words, want) in [(FLAG_TRUE, true), (FLAG_FALSE, false)] {
            for word in words {
                for text in [
                    word.to_owned(),
                    word.to_ascii_uppercase(),
                    alternating(word),
                    format!(" {} \n", alternating(word)),
                ] {
                    assert_eq!(parse_flag(&text), Some(want), "{text:?}");
                }
            }
        }
        for text in [
            "",
            " \n",
            "2",
            "01",
            "enabled",
            "yes please",
            "ｙｅｓ",
            "of",
            "onn",
            "1.0",
            "日本",
        ] {
            assert_eq!(parse_flag(text), None, "{text:?}");
        }
    }

    #[test]
    fn parse_bool_agrees_with_the_literal_lexer() {
        // One datum, two readers: a word reads through `bool.from_str` exactly when the lexer
        // takes it as one `true` or `false` literal, and to the same value.
        use afkd_lang::{lex, Keyword, TokenKind};
        for text in [
            "true", "false", "True", "FALSE", "tru", "truex", "yes", "1", "nil",
        ] {
            let lexed = lex(text);
            let literal = match (lexed.tokens.as_slice(), lexed.diagnostics.is_empty()) {
                ([token, eof], true) if eof.kind == TokenKind::Eof => match token.kind {
                    TokenKind::Kw(Keyword::True) => Some(true),
                    TokenKind::Kw(Keyword::False) => Some(false),
                    _ => None,
                },
                _ => None,
            };
            assert_eq!(parse_bool(text).ok(), literal, "{text:?}");
        }
    }

    #[test]
    fn bool_to_str_and_from_str_round_trip() {
        // `bool.to_str` writes what `bool.from_str` reads back, and `bool.parse_str` reads
        // every text `bool.from_str` reads, to the same value.
        for b in [true, false] {
            let text = Val::Bool(b).interp_text().unwrap();
            assert_eq!(parse_bool(&text), Ok(b), "{text:?}");
        }
        for text in ["true", "false", " false\n", "\ttrue\r\n"] {
            assert_eq!(parse_flag(text), parse_bool(text).ok(), "{text:?}");
        }
    }
}
