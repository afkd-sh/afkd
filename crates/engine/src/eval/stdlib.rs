//! The std namespaces (reference §14.3, §14.4, §14.6, §14.7, §14.8-§14.20) and `float` and
//! `int` (§14.2), and the `list` and `map` calls but `list.push` and `map.delete` (§14.24,
//! §14.25): each over the seam or the interpreter's leaf that does it, its outcome a value,
//! or a result of a value or `nil` and a package's error; and the agent packages' `session`
//! (§7.5), which only makes a value. `time.now` reads both clocks, and it, the other `time`
//! calls but `time.sleep`, `json.decode` and `json.encode`, `afkd.get_capacity` in a daemon's
//! run, `afkd.is_stopping`, which reads the run's stop token, `io.read_line`, which asks the
//! run's reporter, `io.print`, `io.println` and `io.eprintln`, which write through the
//! command seam, `os.platform`, `os.hostname` and `os.which`, which read the host seam,
//! `str.sha256` and `fs.sha256`, which reads through the file seam, the `re`, `math`, `csv`
//! and other `str` calls, the `path` calls, of which `path.home` reads the host seam, and
//! the `rnd` calls, which draw from the random seam, open no node. A script's `afkd` call
//! on a service or a lane opens a `Lifecycle` node around the request its reporter sends to
//! the daemon. The `git` calls but `git.worktree` run in [`super::git`], each as a `Cmd`
//! node. A `net` call opens an `Http` node around the request it sends through the http
//! seam. `fs.list_dir`, `fs.glob`, `fs.stat`, `fs.copy`, `fs.move`, `fs.append_file` and
//! `fs.symlink` run in [`super::fs`], where the three reads open no node either.

use std::io;
use std::time::{Duration, Instant};

use afkd_lang::ast::{BinaryOp, DefKind};
use afkd_lang::ir::{self, Arg, DefRef};
use afkd_lang::stdcore::num::{parse_bool, parse_flag, parse_float, parse_int};
use afkd_lang::stdcore::{self, path, str};
use afkd_lang::{
    csv, fold_name, re, Float, LifecycleAction, Queue, ReplyShape, MAX_QUEUE_CAPACITY,
    WEEKDAY_TOKENS,
};

use super::frame::Frame;
use super::hash;
use super::json;
use super::leaves::targets_self;
use super::math;
use super::rnd;
use super::value::{self, done, outcome, record, CallError, Session, Time, Val};
use super::{expected, ms, spelled, Evaluator, Fault, SelfAction};
use crate::command::ShellRequest;
use crate::context::RunContext;
use crate::control::{LifecycleOutcome, QUIT_REFUSAL};
use crate::daemoncall::{Daemon, DaemonReply, DaemonRequest, DaemonTarget};
use crate::http::{with_content_type, HttpRequest, HttpResponse};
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
    /// `fs.read_file(path)`'s result (§14.2): `Ok` of the file's text, or `Err` of the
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

    /// `fs.sha256(path)`'s result (§14.13): `Ok` of the SHA-256 of the file's bytes, read in
    /// pieces, or `Err` of the `fs.Error` of why it could not be read, worded as
    /// `fs.read_file`'s. A fault is an argument the checker rules out.
    fn fs_sha256(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let given = string(frame, path, "fs.sha256's path")?;
        let path = ctx.resolve_path(&given);
        let digest = self.seams.fs.open(&path).and_then(hash::sha256_read);
        Ok(outcome(match digest {
            Ok(digest) => Ok(Val::Str(digest)),
            Err(err) => Err(CallError::new(read_reason(&err)).with("path", given)),
        }))
    }

    /// `list.slice(xs, from, ~to)` (§14.24) and `str.slice(s, from, ~to)` (§14.19) of package
    /// `ns`: the items of a list, or the characters of a string, from `from` up to `to`, each
    /// index clamped to its length, so it never fails. `first` is the name of the first
    /// parameter, `xs` or `s`. A fault is an argument the checker rules out.
    fn slice(
        &self,
        frame: &mut Frame,
        ns: &str,
        first: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [xs, from, to] = self.bind(frame, args, [first, "from", "to"], ctx)?;
        let from = int(frame, from, &format!("{ns}.slice's from"))?;
        let to = match to {
            None | Some(Val::Nil) => None,
            Some(Val::Int(to)) => Some(to),
            Some(other) => {
                let what = format!("{ns}.slice's to");
                return Err(frame.fault(expected(&what, "an int", &other)));
            }
        };
        match xs {
            Some(Val::List(mut items)) if ns == "list" => {
                let range = stdcore::clamp_range(items.len(), from, to);
                Ok(Val::List(items.drain(range).collect()))
            }
            Some(Val::Str(text)) if ns == "str" => {
                let range = stdcore::clamp_range(text.chars().count(), from, to);
                let taken = text.chars().skip(range.start).take(range.len());
                Ok(Val::Str(taken.collect()))
            }
            _ if ns == "list" => Err(frame.fault("list.slice takes a list")),
            _ => Err(frame.fault("str.slice takes a str")),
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
                stdcore::math::round(x, places).map(Val::Float)
            }
            "floor" | "ceil" => {
                let [x] = self.bind(frame, args, ["x"], ctx)?;
                let x = float(frame, x, &format!("math.{name}'s x"))?;
                let whole = if name == "floor" {
                    stdcore::math::floor(x)
                } else {
                    stdcore::math::ceil(x)
                };
                whole.map(Val::Float)
            }
            "pow" => {
                let [x, y] = self.bind(frame, args, ["x", "y"], ctx)?;
                let x = float(frame, x, "math.pow's x")?;
                let y = float(frame, y, "math.pow's y")?;
                stdcore::math::pow(x, y).map(Val::Float)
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
                csv::separator(&sep)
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

    /// An http call's result (§14.17), its request sent as an `Http` node labelled
    /// `net.<name>(args)`, and relabelled with the status an answer gives: `Ok` of the response,
    /// whatever its status; or `Err` of the `net.Http_Error` of why no answer came. A negative
    /// timeout fails the run; a fault of another wording is an argument the checker rules out.
    fn http(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (method, url, body, headers, timeout, written) = match name {
            "http_get" => {
                let ([url, headers, timeout], written) =
                    self.bind_written_http(frame, args, ["url", "headers", "timeout"], ctx)?;
                ("GET".to_owned(), url, None, headers, timeout, written)
            }
            "http_post" => {
                let ([url, body, headers, timeout], written) = self.bind_written_http(
                    frame,
                    args,
                    ["url", "body", "headers", "timeout"],
                    ctx,
                )?;
                let body = string(frame, body, "net.http_post's body")?;
                (
                    "POST".to_owned(),
                    url,
                    Some(body),
                    headers,
                    timeout,
                    written,
                )
            }
            _ => {
                let ([method, url, body, headers, timeout], written) = self.bind_written_http(
                    frame,
                    args,
                    ["method", "url", "body", "headers", "timeout"],
                    ctx,
                )?;
                let method = string(frame, method, "net.http_request's method")?;
                let body = match body {
                    None => String::new(),
                    body => string(frame, body, "net.http_request's body")?,
                };
                let body = Some(body).filter(|body| !body.is_empty());
                (
                    method.to_ascii_uppercase(),
                    url,
                    body,
                    headers,
                    timeout,
                    written,
                )
            }
        };
        let url = string(frame, url, &format!("net.{name}'s url"))?;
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
                let what = format!("net.{name}'s headers");
                return Err(frame.fault(expected(&what, "a map[str, str]", &other)));
            }
        };
        let timeout = match timeout {
            None => HTTP_TIMEOUT,
            Some(Val::Duration(ms)) => Duration::from_millis(
                u64::try_from(ms)
                    .map_err(|_| frame.fault(format!("net.{name}'s timeout cannot be negative")))?,
            ),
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
        // The headers, which may carry a credential, are `{…}` in what the call writes, and
        // a URL's userinfo password is `***`.
        let label = format!("net.{name}({written})");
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
                // An answer is the call's value whatever its status, but a refusal or an
                // error status is a step that failed.
                if response.status >= 400 {
                    ctx.trace
                        .failed(Some(id), format!("HTTP {}", response.status));
                    (NodeStatus::Failed, Some(OutSize::Bytes(size)))
                } else {
                    (NodeStatus::Ok, Some(OutSize::Bytes(size)))
                }
            }
            Err(err) => {
                // A transport error may quote the request's URL, whose password stays out
                // of the trace as it does of the label.
                let shown = crate::http::without_password(&request.url);
                let why = err.to_string().replace(&request.url, &shown);
                ctx.trace.failed(Some(id), why);
                (NodeStatus::Failed, None)
            }
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), out, None, None, None);
        Ok(outcome(match answer {
            Ok(response) => Ok(http_response(response)),
            Err(err) => Err(CallError::new(err.to_string())),
        }))
    }

    /// `fs.write_file(path, text)` (§14.2) as its own node: `Ok()`, or `Err` of the
    /// `fs.Error` of why `text` could not be written.
    fn fs_write_file(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let ([path, text], written) = self.bind_written(frame, args, ["path", "text"], ctx)?;
        let given = string(frame, path, "fs.write_file's path")?;
        let text = string(frame, text, "fs.write_file's text")?;
        let path = ctx.resolve_path(&given);
        let label = format!("fs.write_file({written})");
        let written = self.fs_node(
            label,
            ctx,
            || self.seams.fs.write(&path, &text),
            write_reason,
        );
        Ok(done(written.err().map(|err| {
            CallError::new(write_reason(&err)).with("path", given)
        })))
    }

    /// `json.decode[T](text)`'s result (§14.10): `Ok` of the text as a value of `shape`, the
    /// shape of `T`; or `Err` of the `json.Error` of where it falls short, whose `path` is that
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
                    "trim_start" => Val::Str(s.trim_start().to_owned()),
                    "trim_end" => Val::Str(s.trim_end().to_owned()),
                    "lower" => Val::Str(s.to_lowercase()),
                    _ => Val::Str(s.to_uppercase()),
                })
            }
        }
    }

    /// A `rnd` call's value (§14.20), drawn from the random seam, or the fault of why it has
    /// none, named for the function: a range that holds no number, or a source that cannot
    /// be read. A fault of another wording is an argument the checker rules out.
    fn rnd(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let random = self.seams.random;
        let draw = |bytes: &mut [u8]| {
            random
                .fill(bytes)
                .map_err(|err| format!("the random source failed: {err}"))
        };
        let word = || {
            let mut bytes = [0; 8];
            draw(&mut bytes).map(|()| u64::from_le_bytes(bytes))
        };
        let drawn = match name {
            "int" => {
                let [from, to] = self.bind(frame, args, ["from", "to"], ctx)?;
                let from = int(frame, from, "rnd.int's from")?;
                let to = int(frame, to, "rnd.int's to")?;
                rnd::int(from, to, word).map(Val::Int)
            }
            "float" => {
                self.bind(frame, args, [], ctx)?;
                word().and_then(rnd::float).map(Val::Float)
            }
            _ => {
                self.bind(frame, args, [], ctx)?;
                let mut bytes = [0; rnd::UUID_BYTES];
                draw(&mut bytes).map(|()| Val::Str(rnd::uuid_v4(bytes)))
            }
        };
        drawn.map_err(|reason| frame.fault(format!("rnd.{name}: {reason}")))
    }

    /// Calls the std function `name` of namespace `ns`, or of the prelude when `ns` is
    /// `None`, that `sh`, `exec`, `len`, `list.push` and `map.delete` aside.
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
                    text: Some(wall.rfc3339),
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
                let seconds = int(frame, seconds, "time.from_unix's seconds")?;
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
                // Give the `time.Weekday` member, whose value is its name.
                Ok(Val::Str(
                    WEEKDAY_TOKENS[usize::from(weekday.index())].to_owned(),
                ))
            }
            (Some("time"), "format") => {
                let [t, layout] = self.bind(frame, args, ["t", "layout"], ctx)?;
                let t = time(frame, t, "time.format's time")?;
                let layout = string(frame, layout, "time.format's layout")?;
                Ok(Val::Str(self.seams.unix.format(t.unix, &layout)))
            }
            (Some("time"), "parse") => self.time_parse(frame, args, ctx),
            // The text of a time: RFC 3339 in the run's zone (§14.8).
            (Some("time"), "to_str") => {
                let [t] = self.bind(frame, args, ["t"], ctx)?;
                let t = time(frame, t, "time.to_str's time")?;
                Ok(Val::Str(self.time_text(&t)))
            }
            (Some("duration"), "to_str") => {
                let [d] = self.bind(frame, args, ["d"], ctx)?;
                match d {
                    Some(d @ Val::Duration(_)) => {
                        Ok(Val::Str(d.interp_text().map_err(|m| frame.fault(m))?))
                    }
                    other => {
                        Err(frame.fault(expected_opt("duration.to_str's d", "a duration", other)))
                    }
                }
            }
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
            (Some(ns @ ("int" | "float" | "bool")), "to_str") => {
                let [value] = self.bind(frame, args, [to_str_param(ns)], ctx)?;
                to_str(frame, ns, value)
            }
            (Some("bool"), "from_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "bool.from_str's argument")?;
                Ok(parsed(parse_bool(&text).map(Val::Bool)))
            }
            (Some("bool"), "parse_str") => {
                let [text] = self.bind(frame, args, ["s"], ctx)?;
                let text = string(frame, text, "bool.parse_str's argument")?;
                Ok(parse_flag(&text).map_or(Val::Nil, Val::Bool))
            }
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
            (Some("str"), "sha256") => {
                let [text] = self.bind(frame, args, ["text"], ctx)?;
                let text = string(frame, text, "str.sha256's text")?;
                Ok(Val::Str(stdcore::hash::sha256_text(&text)))
            }
            // A member that carries nothing is its name; one that carries values, a `Member`.
            (Some("str"), "from_enum") => {
                let [x] = self.bind(frame, args, ["x"], ctx)?;
                match x {
                    Some(Val::Str(name)) => Ok(Val::Str(name)),
                    Some(Val::Member(member)) => Ok(Val::Str(member.name)),
                    _ => Err(frame.fault("str.from_enum takes an enum value".to_owned())),
                }
            }
            (Some("re"), "match") => {
                let [text, pattern] = self.bind(frame, args, ["s", "pattern"], ctx)?;
                let pattern = string(frame, pattern, "re.match's pattern")?;
                let text = string(frame, text, "re.match's text")?;
                Ok(matched(re::is_match(&pattern, &text).map(Val::Bool)))
            }
            (Some("re"), "find_all") => {
                let [text, pattern] = self.bind(frame, args, ["s", "pattern"], ctx)?;
                let pattern = string(frame, pattern, "re.find_all's pattern")?;
                let text = string(frame, text, "re.find_all's text")?;
                let found = re::find_all(&pattern, &text)
                    .map(|found| Val::List(found.into_iter().map(Val::Str).collect()));
                Ok(matched(found))
            }
            (Some("re"), "replace") => {
                let [text, pattern, replacement] =
                    self.bind(frame, args, ["s", "pattern", "replacement"], ctx)?;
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
            (Some("net"), "http_get" | "http_post" | "http_request") => {
                self.http(frame, name, args, ctx)
            }
            (Some("path"), "join" | "base" | "dir" | "ext" | "abs" | "home") => {
                self.path(frame, name, args, ctx)
            }
            (
                Some("str"),
                "split" | "join" | "lines" | "trim" | "trim_start" | "trim_end" | "replace"
                | "contains" | "starts_with" | "ends_with" | "lower" | "upper",
            ) => self.str(frame, name, args, ctx),
            (Some("rnd"), "int" | "float" | "uuid_v4") => self.rnd(frame, name, args, ctx),
            (Some("list"), "map" | "filter" | "any" | "all" | "find" | "sort_by")
            | (Some("fn"), "compose") => self.higher(frame, name, args, ctx),
            (Some("list"), "concat") => match self.bind(frame, args, ["a", "b"], ctx)? {
                [Some(Val::List(mut items)), Some(Val::List(more))] => {
                    items.extend(more);
                    Ok(Val::List(items))
                }
                _ => Err(frame.fault("list.concat takes two lists")),
            },
            (Some("result"), "is_ok" | "is_err") => match self.bind(frame, args, ["r"], ctx)? {
                [Some(v @ (Val::Ok(_) | Val::Err(_)))] => {
                    Ok(Val::Bool(matches!(v, Val::Ok(_)) == (name == "is_ok")))
                }
                _ => Err(frame.fault(format!("result.{name} takes a result"))),
            },
            // The `Ok` value of a result, or `nil` for an `Err` (§3.5).
            (None, "ok") => match self.bind(frame, args, ["r"], ctx)? {
                [Some(Val::Ok(value))] => Ok(*value),
                [Some(Val::Err(_))] => Ok(Val::Nil),
                _ => Err(frame.fault("ok takes a result")),
            },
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
            (Some("list"), "contains") => match self.bind(frame, args, ["xs", "x"], ctx)? {
                [Some(Val::List(items)), Some(x)] => Ok(Val::Bool(value::contains(&items, &x))),
                _ => Err(frame.fault("list.contains takes a list and a value")),
            },
            (Some("list"), "sort") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(items))] => value::sorted(items)
                    .map(Val::List)
                    .map_err(|message| frame.fault(message)),
                _ => Err(frame.fault("list.sort takes a list")),
            },
            (Some("list"), "reverse") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(mut items))] => {
                    items.reverse();
                    Ok(Val::List(items))
                }
                _ => Err(frame.fault("list.reverse takes a list")),
            },
            (Some("list"), "slice") => self.slice(frame, "list", "xs", args, ctx),
            (Some("str"), "slice") => self.slice(frame, "str", "s", args, ctx),
            (Some("list"), "unique") => match self.bind(frame, args, ["xs"], ctx)? {
                [Some(Val::List(items))] => Ok(Val::List(value::unique(items))),
                _ => Err(frame.fault("list.unique takes a list")),
            },
            (Some("map"), "keys") => match self.bind(frame, args, ["m"], ctx)? {
                [Some(Val::Map(entries))] => {
                    Ok(Val::List(entries.into_keys().map(Val::Str).collect()))
                }
                _ => Err(frame.fault("map.keys takes a map")),
            },
            (Some("map"), "values") => match self.bind(frame, args, ["m"], ctx)? {
                [Some(Val::Map(entries))] => Ok(Val::List(entries.into_values().collect())),
                _ => Err(frame.fault("map.values takes a map")),
            },
            // An enum key is its member's name at run time, as `map.delete`'s.
            (Some("map"), "has_key") => match self.bind(frame, args, ["m", "key"], ctx)? {
                [Some(Val::Map(entries)), Some(Val::Str(key))] => {
                    Ok(Val::Bool(entries.contains_key(&key)))
                }
                _ => Err(frame.fault("map.has_key takes a map and a key")),
            },
            (Some("fs"), "read_file") => self.fs_read_file(frame, args, ctx),
            (Some("fs"), "write_file") => self.fs_write_file(frame, args, ctx),
            (Some("fs"), "list_dir") => self.fs_list_dir(frame, args, ctx),
            (Some("fs"), "glob") => self.fs_glob(frame, args, ctx),
            (Some("fs"), "stat") => self.fs_stat(frame, args, ctx),
            (Some("fs"), "sha256") => self.fs_sha256(frame, args, ctx),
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
                let ([path, parents], written) =
                    self.bind_written(frame, args, ["path", "parents"], ctx)?;
                let path = string(frame, path, "the path")?;
                let parents = flag(frame, parents, "parents")?;
                let fault = self.seams.create_dir(&path, parents, &written, ctx);
                Ok(fs_done(path, fault))
            }
            (Some("fs"), "remove_file") => {
                let ([path, force], written) =
                    self.bind_written(frame, args, ["path", "force"], ctx)?;
                let path = string(frame, path, "the path")?;
                let force = flag(frame, force, "force")?;
                let fault = self.seams.delete_file(&path, force, &written, ctx);
                Ok(fs_done(path, fault))
            }
            (Some("fs"), "remove_dir") => {
                let ([path, recursive, force], written) =
                    self.bind_written(frame, args, ["path", "recursive", "force"], ctx)?;
                let path = string(frame, path, "the path")?;
                let recursive = flag(frame, recursive, "recursive")?;
                let force = flag(frame, force, "force")?;
                let fault = self
                    .seams
                    .delete_dir(&path, recursive, force, &written, ctx);
                Ok(fs_done(path, fault))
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
                let ([daemon], written) = self.bind_written(frame, args, ["daemon"], ctx)?;
                let call = format!("afkd.{call}");
                let label = format!("{call}({written})");
                let fault = match daemon_arg(frame, daemon)? {
                    Some(daemon) => {
                        let request = match call.as_str() {
                            "afkd.reload" => DaemonRequest::Reload,
                            _ => DaemonRequest::Quit,
                        };
                        daemon
                            .target(&call)
                            .and_then(|target| {
                                let node = (NodeKind::Lifecycle, label, String::new());
                                self.over_endpoint(node, target, &request, ctx)
                            })
                            .err()
                    }
                    None if call == "afkd.reload" => self.seams.reload(&label, ctx),
                    None => self.seams.quit(&label, ctx),
                };
                Ok(done(fault.map(|fault| daemon_error("", fault))))
            }
            (Some("afkd"), "is_stopping") => {
                self.bind(frame, args, [], ctx)?;
                Ok(Val::Bool(ctx.control.is_stopping(&ctx.stop)))
            }
            (Some("afkd"), "set_capacity") => {
                let ([queue, capacity, daemon], written) =
                    self.bind_written(frame, args, ["q", "capacity", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let capacity = match capacity {
                    Some(Val::Int(capacity)) => capacity,
                    other => return Err(frame.fault(expected_opt("capacity", "an int", other))),
                };
                let daemon = daemon_arg(frame, daemon)?;
                Ok(self.set_capacity(&queue, capacity, &written, daemon.as_ref(), ctx))
            }
            (Some("afkd"), "get_capacity") => {
                let ([queue, daemon], written) =
                    self.bind_written(frame, args, ["q", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let daemon = daemon_arg(frame, daemon)?;
                Ok(self.get_capacity(&queue, &written, daemon.as_ref(), ctx))
            }
            (Some("afkd"), "reset_capacity") => {
                let ([queue, daemon], written) =
                    self.bind_written(frame, args, ["q", "daemon"], ctx)?;
                let queue = string(frame, queue, "the queue")?;
                let daemon = daemon_arg(frame, daemon)?;
                match endpoint("afkd.reset_capacity", daemon.as_ref(), ctx) {
                    Ok(None) => {}
                    Ok(Some(target)) => {
                        let request = DaemonRequest::ResetCapacity(queue.clone());
                        let node = lane_node("reset_capacity", &written, "declared capacity");
                        let reply = self.over_endpoint(node, target, &request, ctx);
                        return Ok(done(reply.err().map(|error| daemon_error("", error))));
                    }
                    Err(error) => return Ok(done(Some(daemon_error("", error)))),
                }
                // The load bounds a declared capacity, so it is set as it is.
                let Some(declared) = self.declared_lane(&ctx.qualified(&queue)) else {
                    let error = format!("no queue {queue} is declared");
                    return Ok(done(Some(daemon_error("", error))));
                };
                let detail = format!("capacity {}", declared.capacity);
                let node = lane_node("reset_capacity", &written, &detail);
                self.seams
                    .set_queue_capacity(&declared.name, declared.capacity, node, ctx);
                Ok(done(None))
            }
            (Some("afkd"), "connect") => {
                let [endpoint, password] = self.bind(frame, args, ["endpoint", "password"], ctx)?;
                let endpoint = string(frame, endpoint, "the endpoint")?;
                let password = optional_string(frame, password, "the password")?;
                Ok(Val::Daemon(Box::new(Daemon::new(endpoint, password))))
            }
            (Some("git"), name) if name != "worktree" => self.git(frame, name, args, ctx),
            // The checker gives `session` only to a declared agent kind that has sessions.
            (Some(kind), "session") => {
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
            (None, "queue") | (Some("git"), "worktree") | (Some("env"), "vars") => {
                Err(frame
                    .fault("an afkd.Scope is only valid directly after with (reference §4.12)"))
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

    /// `time.parse(text, layout)`'s result (§14.8): `Ok` of the time `text`, trimmed of the
    /// whitespace around it, names when read by `layout`; or `Err` of the `time.Error` of why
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
            text: Some(wall.rfc3339),
        }))
    }

    /// `afkd.<verb>(s, wait = false, timeout = 10m, daemon = nil)` (§14.3): the lifecycle
    /// send as a `Lifecycle` node, or, on the running service, the action deferred until the
    /// code ends. `s` is the service's name, or `self`. A call with a `daemon` goes to that
    /// daemon, and a script, which has no supervisor, goes to its own: the daemon reached
    /// judges the name. In a daemon's run, the run's control handle judges it against the
    /// daemon's services, so a name it has no service by is a no-op.
    fn service_action(
        &self,
        frame: &mut Frame,
        action: LifecycleAction,
        verb: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let ([service, wait, timeout, daemon], written) =
            self.bind_written(frame, args, ["s", "wait", "timeout", "daemon"], ctx)?;
        let daemon = daemon_arg(frame, daemon)?;
        let name = match service {
            Some(Val::Str(name)) => name,
            // `self`.
            service => def(frame, service, DefKind::Service)?,
        };
        // The service its configuration declares, unless another daemon judges the name.
        let name = match daemon {
            Some(_) => name,
            None => ctx.qualified(&name),
        };
        let wait = match wait {
            None => false,
            Some(Val::Bool(wait)) => wait,
            Some(other) => return Err(frame.fault(expected("wait", "a bool", &other))),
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
        let label = format!("{call}({written})");
        // Another daemon's service is never the running one.
        if daemon.is_none() && targets_self(ctx, &name) {
            if wait {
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
                action,
                name,
                family,
            });
            return Ok(done(None));
        }
        match endpoint(&call, daemon.as_ref(), ctx) {
            Ok(None) => {}
            Ok(Some(target)) => {
                let request = DaemonRequest::Lifecycle {
                    action,
                    service: name.clone(),
                    wait,
                    timeout,
                };
                let node = (NodeKind::Lifecycle, label, String::new());
                let reply = self.over_endpoint(node, target, &request, ctx);
                return Ok(done(reply.err().map(|error| daemon_error(&name, error))));
            }
            Err(error) => return Ok(done(Some(daemon_error(&name, error)))),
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
    /// `error`, and returns the call's value: `Ok()`, or `Err` of the `afkd.Daemon_Error`
    /// naming `name`.
    fn closed_lifecycle(
        &self,
        id: u64,
        started: Instant,
        name: &str,
        error: Option<String>,
        ctx: &RunContext,
    ) -> Val {
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match &error {
            Some(error) => {
                ctx.trace.failed(Some(id), error.clone());
                NodeStatus::Failed
            }
            None => NodeStatus::Ok,
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), None, None, None, None);
        done(error.map(|error| daemon_error(name, error)))
    }

    /// `afkd.get_capacity(q)`'s result (§14.4): `Ok` of `queue`'s capacity as it is now, the
    /// declared one or the one last set on its lane; or `Err` of an `afkd.Daemon_Error` when no
    /// lane of that name is declared. Without the daemon's lanes nothing can have changed a
    /// lane, so the declared capacity is the one it has. A script, or a call with a
    /// `daemon`, asks that daemon.
    fn get_capacity(
        &self,
        queue: &str,
        written: &str,
        daemon: Option<&Daemon>,
        ctx: &RunContext,
    ) -> Val {
        let request = DaemonRequest::GetCapacity(queue.to_owned());
        let reply = match endpoint(request.call_name(), daemon, ctx) {
            Ok(None) => None,
            Ok(Some(target)) => {
                let node = lane_node("get_capacity", written, "read");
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
                Err(error) => outcome(Err(daemon_error("", error))),
            };
        }
        let Some(declared) = self.declared_lane(&ctx.qualified(queue)) else {
            let error = format!("no queue {queue} is declared");
            return outcome(Err(daemon_error("", error)));
        };
        let places = self
            .seams
            .lanes
            .and_then(|lanes| lanes.capacity(&declared.name))
            .unwrap_or(declared.capacity);
        let capacity = i64::try_from(places).unwrap_or(i64::MAX);
        Val::Ok(Box::new(Val::Int(capacity)))
    }

    /// Sets `queue`'s capacity to `capacity`, `Ok()`, or gives `Err` of an
    /// `afkd.Daemon_Error` outside `0..=MAX_QUEUE_CAPACITY` (§14.4). A script, or a call with a
    /// `daemon`, asks that daemon.
    fn set_capacity(
        &self,
        queue: &str,
        capacity: i64,
        written: &str,
        daemon: Option<&Daemon>,
        ctx: &RunContext,
    ) -> Val {
        let Some(places) = usize::try_from(capacity)
            .ok()
            .filter(|&n| n <= MAX_QUEUE_CAPACITY)
        else {
            let error = format!("capacity must be 0 to {MAX_QUEUE_CAPACITY}, not {capacity}");
            return done(Some(daemon_error("", error)));
        };
        let request = DaemonRequest::SetCapacity {
            queue: queue.to_owned(),
            capacity,
        };
        match endpoint(request.call_name(), daemon, ctx) {
            Ok(None) => {}
            Ok(Some(target)) => {
                let node = lane_node("set_capacity", written, &format!("capacity {capacity}"));
                let reply = self.over_endpoint(node, target, &request, ctx);
                return done(reply.err().map(|error| daemon_error("", error)));
            }
            Err(error) => return done(Some(daemon_error("", error))),
        }
        let queue = ctx.qualified(queue);
        let queue = self
            .declared_lane(&queue)
            .map_or(queue.as_str(), |declared| &declared.name);
        let node = lane_node("set_capacity", written, &format!("capacity {places}"));
        self.seams.set_queue_capacity(queue, places, node, ctx);
        done(None)
    }

    /// Serves `request` on the daemon `target` names through the run's reporter, as the
    /// `Lifecycle` node `node`, whose label names the endpoint of another daemon: `afkd.stop
    /// develop at ci.example:8788`.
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

    /// The declared lane `written` names, matched as `afk queue` matches one, case aside,
    /// as the load check matched it. A run passes the name its configuration declares.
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

/// A `net.Http_Response` (§14.17): a map of its status, headers and body, as a struct is at
/// run time.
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

/// What an `fs` call on `path`, as the call was given it, returns: `Ok()`, or `Err` of
/// the `fs.Error` of its leaf's `fault`.
fn fs_done(path: String, fault: Option<String>) -> Val {
    done(fault.map(|fault| CallError::new(fault).with("path", path)))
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

/// The `Lifecycle` node a lane call `afkd.<verb>(args)` opens, `args` as the call writes them,
/// with `detail`, as `Interpreter::set_queue_capacity`'s.
fn lane_node(verb: &str, written: &str, detail: &str) -> (NodeKind, String, String) {
    (
        NodeKind::Lifecycle,
        format!("afkd.{verb}({written})"),
        detail.to_owned(),
    )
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
fn daemon_error(service: &str, message: String) -> CallError {
    CallError::new(message).with("service", service.to_owned())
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

/// A parse's result (§14.9): `Ok` of the value, or `Err` of an `int.Error`, a `float.Error`
/// or a `bool.Error` whose `message` is the bare reason.
fn parsed(value: Result<Val, &'static str>) -> Val {
    outcome(value.map_err(|reason| CallError::new(reason.to_owned())))
}

/// An `re` call's result (§14.14): `Ok` of its value, or `Err` of an `re.Error` whose `message`
/// says why the pattern is invalid.
fn matched(value: Result<Val, String>) -> Val {
    outcome(value.map_err(CallError::new))
}

/// A string argument, which the checker requires.
pub(super) fn string(frame: &Frame, value: Option<Val>, what: &str) -> Result<String, Fault> {
    match value {
        Some(Val::Str(text)) => Ok(text),
        other => Err(frame.fault(expected_opt(what, "a str", other))),
    }
}

/// An optional string argument: `None` for one not passed or `nil`.
pub(super) fn optional_string(
    frame: &Frame,
    value: Option<Val>,
    what: &str,
) -> Result<Option<String>, Fault> {
    match value {
        None | Some(Val::Nil) => Ok(None),
        Some(Val::Str(text)) => Ok(Some(text)),
        Some(other) => Err(frame.fault(expected(what, "a str or nil", &other))),
    }
}

/// A `time.Time` argument (§14.8).
fn time(frame: &Frame, value: Option<Val>, what: &str) -> Result<Box<Time>, Fault> {
    match value {
        Some(Val::Time(time)) => Ok(time),
        other => Err(frame.fault(expected_opt(what, "a time.Time", other))),
    }
}

/// An int argument.
fn int(frame: &Frame, value: Option<Val>, what: &str) -> Result<i64, Fault> {
    match value {
        Some(Val::Int(n)) => Ok(n),
        other => Err(frame.fault(expected_opt(what, "an int", other))),
    }
}

/// A float argument.
fn float(frame: &Frame, value: Option<Val>, what: &str) -> Result<Float, Fault> {
    match value {
        Some(Val::Float(x)) => Ok(x),
        other => Err(frame.fault(expected_opt(what, "a float", other))),
    }
}

/// A `list[int]` or `list[float]` argument: its items, each checked to be a number, so no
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

/// A `list[list[str]]` argument: its rows of fields, each checked to be a string.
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

/// A `list[str]` argument: its items, each checked to be a string.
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

/// The parameter of `ns.to_str` (§14.9): `n` for `int`, `x` for `float`, `b` for `bool`.
fn to_str_param(ns: &str) -> &'static str {
    match ns {
        "int" => "n",
        "float" => "x",
        _ => "b",
    }
}

/// What `int.to_str`, `float.to_str` or `bool.to_str`, by `ns`, gives `value` (§14.9): the
/// text `#{…}` gives it.
///
/// # Errors
///
/// A value of another type, which the checker rules out.
pub(super) fn to_str(frame: &Frame, ns: &str, value: Option<Val>) -> Result<Val, Fault> {
    let fits = matches!(
        (ns, &value),
        ("int", Some(Val::Int(_))) | ("float", Some(Val::Float(_))) | ("bool", Some(Val::Bool(_)))
    );
    match value {
        Some(value) if fits => value
            .interp_text()
            .map(Val::Str)
            .map_err(|m| frame.fault(m)),
        other => {
            let what = format!("{ns}.to_str's {}", to_str_param(ns));
            let kind = match ns {
                "int" => "an int",
                "float" => "a float",
                _ => "a bool",
            };
            Err(frame.fault(expected_opt(&what, kind, other)))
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
/// `None`, that the interpreter does not run, citing the language reference's section on it.
pub(super) fn cannot_run_yet(frame: &Frame, ns: Option<&str>, name: &str) -> Fault {
    let qualified = match ns {
        None => name.to_owned(),
        Some(ns) => format!("{ns}.{name}"),
    };
    let section = std_section(ns, name);
    frame.fault(format!(
        "`{qualified}` cannot run yet (reference §{section})"
    ))
}

/// The section of the language reference (`docs/language/reference.md`) that documents std
/// function `ns.name`, or the prelude's when `ns` is `None`: the subsection of §14 for its
/// package. A test holds this table to the reference's headings.
fn std_section(ns: Option<&str>, name: &str) -> &'static str {
    match (ns, name) {
        (None, _) => "14.2",
        (Some("fs"), _) => "14.3",
        (Some("git"), _) => "14.4",
        (Some("env"), _) => "14.5",
        (Some("afkd"), "start" | "stop" | "restart" | "run") => "14.6",
        (Some("afkd"), _) => "14.7",
        (Some("time"), _) => "14.8",
        (Some("int" | "float" | "bool"), _) => "14.9",
        (Some("json"), _) => "14.10",
        (Some("io"), _) => "14.11",
        (Some("os"), _) => "14.12",
        (Some("re"), _) => "14.14",
        (Some("math"), _) => "14.15",
        (Some("csv"), _) => "14.16",
        (Some("net"), _) => "14.17",
        (Some("path"), _) => "14.18",
        (Some("str"), _) => "14.19",
        (Some("rnd"), _) => "14.20",
        (Some("fn"), _) => "14.21",
        (Some("list"), _) => "14.24",
        (Some("map"), _) => "14.25",
        (Some("result"), _) => "14.26",
        (Some("duration"), _) => "14.27",
        (Some("test"), _) => "14.28",
        _ => "14",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// `std_section` names, for every call a signature table of the reference's §14 lists,
    /// the subsection that table is in: the table is read off the reference's headings, so a
    /// renumbered reference fails here rather than leaving a fault citing the wrong section.
    #[test]
    fn every_std_section_is_the_reference_subsection_that_documents_the_call() {
        let reference = include_str!("../../../../docs/language/reference.md");
        let start = reference
            .find("\n## 14. ")
            .expect("the reference has a §14");
        let end = reference
            .find("\n## 15. ")
            .expect("the reference has a §15");
        let mut mismatches = Vec::new();
        let mut read: BTreeMap<&str, usize> = BTreeMap::new();
        for part in reference[start..end].split("\n### 14.").skip(1) {
            let (number, body) = part.split_once(' ').expect("a subsection has a title");
            let number = format!("14.{number}");
            for row in body.lines().filter(|line| line.starts_with("| `")) {
                let Some((code, _)) = row["| `".len()..].split_once('`') else {
                    continue;
                };
                let Some(head) = code.split(['(', '[']).next().filter(|h| *h != code) else {
                    continue;
                };
                let is_name = |s: &str| {
                    !s.is_empty()
                        && s.chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                };
                let (ns, name) = match head.split_once('.') {
                    Some((ns, name)) if is_name(ns) && is_name(name) => (Some(ns), name),
                    None if is_name(head) => (None, head),
                    _ => continue,
                };
                *read.entry(ns.unwrap_or("the prelude")).or_default() += 1;
                let section = std_section(ns, name);
                if section != number {
                    mismatches.push(format!(
                        "`{head}` is in §{number} but std_section gives §{section}"
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "std_section disagrees with the reference:\n{}",
            mismatches.join("\n")
        );
        for package in [
            "the prelude",
            "afkd",
            "fs",
            "git",
            "env",
            "time",
            "int",
            "float",
            "bool",
            "duration",
            "json",
            "io",
            "os",
            "re",
            "math",
            "csv",
            "net",
            "path",
            "str",
            "rnd",
            "fn",
            "list",
            "map",
            "test",
        ] {
            assert!(
                read.get(package).is_some_and(|rows| *rows > 0),
                "no signature row of {package} was read from §14: {read:?}"
            );
        }
    }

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
