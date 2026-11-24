//! The run's narration: one tree of indented lines rendered from the trace events as they
//! arrive. A [`Narration`] is the channel a run's lines go out on and the [`Level`] it shows,
//! a [`Tree`] turns [`TraceEvent`]s into the [`Line`]s that channel prints, and a
//! [`Narrator`] is the [`TraceSink`] that renders each event, writes its lines and passes the
//! event on, so the console, `run.log`, the daemon log and `afkd top` all show the same text.
//! [`replay`] renders a finished run's events the same way. No time measured: a span is read
//! off the event that closes its node. [`format_duration`] and [`signal_name`] stay here too,
//! for the texts a sleep's label and a failed command's error carry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::log::{LogSink, LogStream};
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus, TraceEvent, TraceNode, TraceSink};

/// Which of a run's steps a channel shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Level {
    /// Every step as it happens: a service's log, and a script run with `-v`.
    #[default]
    Every,
    /// Only the steps that failed, each with the lines above it: a script run without `-v`,
    /// whose failed run ends with its own reason.
    Failures,
}

/// Where a run's narration lines go, how they are framed and which of them show.
#[derive(Clone)]
pub struct Narration {
    /// The destination of the lines, each written on [`LogStream::Stderr`].
    pub sink: Arc<dyn LogSink>,
    /// The bytes written ahead of each line: a service's stamp and `[name]`, or nothing on a
    /// terminal.
    pub prefix: Arc<[u8]>,
    /// Which steps show.
    pub level: Level,
    /// The display width a line is cut at, its indentation and text counted, its prefix not.
    pub width: usize,
}

impl std::fmt::Debug for Narration {
    /// The level, the width and the prefix; the sink is not `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Narration")
            .field("prefix", &String::from_utf8_lossy(&self.prefix))
            .field("level", &self.level)
            .field("width", &self.width)
            .finish_non_exhaustive()
    }
}

/// One line of narration: the text, indentation included and no prefix or newline, and the
/// trace node it is tagged with, which only an agent's text carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The line's text.
    pub text: String,
    /// The node the line is tagged with, so an observer can show it under that node.
    pub node: Option<u64>,
}

/// What the tree remembers of an open node.
#[derive(Debug)]
struct Entry {
    parent: Option<u64>,
    kind: NodeKind,
    label: String,
    detail: String,
    /// An agent's `Failed` error, held for the end line that says it.
    held: Option<String>,
}

/// Whether a node of `kind` has a line of its own; the rest pass their depth on.
fn prints(kind: NodeKind) -> bool {
    !matches!(
        kind,
        NodeKind::Sandbox
            | NodeKind::Queue
            | NodeKind::QueueWait
            | NodeKind::Unqueue
            | NodeKind::Parallel
            | NodeKind::Repeat
            | NodeKind::Guard
            | NodeKind::Sleep
    )
}

/// Whether a node of `kind` prints when it opens; a proc waits until something beneath it
/// prints.
fn prints_on_open(kind: NodeKind) -> bool {
    prints(kind) && kind != NodeKind::Workflow
}

/// The streaming renderer: the trace events of one run in, the lines they print out. The
/// root, the run's own line, is not a node: it prints once something beneath it does.
#[derive(Debug)]
pub struct Tree {
    root: String,
    level: Level,
    width: usize,
    nodes: HashMap<u64, Entry>,
    /// The printing chain, root first, the last line printed belongs to: what the next line
    /// need not repeat. `None` is the root.
    last: Vec<Option<u64>>,
}

impl Tree {
    /// A renderer for the run whose root line is `root`, showing `level`, its lines cut at
    /// `width` display columns.
    pub fn new(root: impl Into<String>, level: Level, width: usize) -> Self {
        let root: String = root.into();
        Self {
            root: fold(&root),
            level,
            width,
            nodes: HashMap::new(),
            last: Vec::new(),
        }
    }

    /// The lines `event` prints, in order.
    pub fn render(&mut self, event: &TraceEvent) -> Vec<Line> {
        let mut out = Vec::new();
        match event {
            TraceEvent::Opened { node, .. } => self.opened(node, &mut out),
            TraceEvent::Relabeled { id, label } => {
                if let Some(entry) = self.nodes.get_mut(id) {
                    entry.label = fold(label);
                }
            }
            TraceEvent::Said { parent, text } => self.said(*parent, text, &mut out),
            TraceEvent::Failed { id, error } => self.failed(*id, error, &mut out),
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                cost,
                turns,
                tokens,
                ..
            } => {
                let usage = Usage {
                    elapsed_ms: *elapsed_ms,
                    cost: *cost,
                    turns: *turns,
                    tokens: *tokens,
                };
                self.closed(*id, *status, &usage, &mut out);
            }
        }
        out
    }

    /// The nearest node at or above `at` that has a line of its own; `None` is the root, as
    /// it is for a node the tree does not know.
    fn owner(&self, mut at: Option<u64>) -> Option<u64> {
        // Bounded, so a malformed run's parent cycle cannot hang the sink.
        for _ in 0..=self.nodes.len() {
            let entry = self.nodes.get(&at?)?;
            if prints(entry.kind) {
                return at;
            }
            at = entry.parent;
        }
        None
    }

    /// The printing nodes from the root down to `owner`, the root first as `None`.
    fn chain(&self, owner: Option<u64>) -> Vec<Option<u64>> {
        let mut chain = Vec::new();
        let mut at = owner;
        for _ in 0..=self.nodes.len() {
            let Some(id) = at else { break };
            if chain.contains(&at) {
                break;
            }
            chain.push(at);
            at = self.owner(self.nodes.get(&id).and_then(|entry| entry.parent));
        }
        chain.push(None);
        chain.reverse();
        chain
    }

    /// The label of `key`, the root's text for `None`.
    fn label(&self, key: Option<u64>) -> &str {
        key.and_then(|id| self.nodes.get(&id))
            .map_or(self.root.as_str(), |entry| entry.label.as_str())
    }

    /// The line `key` prints for itself.
    fn headline(&self, key: Option<u64>) -> String {
        let Some(entry) = key.and_then(|id| self.nodes.get(&id)) else {
            return self.root.clone();
        };
        match entry.kind {
            NodeKind::Cmd if entry.detail == "exec" => entry.label.clone(),
            NodeKind::Cmd => format!("$ {}", entry.label),
            NodeKind::Agent | NodeKind::Tool if !entry.detail.is_empty() => {
                format!("{}  {}", entry.label, entry.detail)
            }
            _ => entry.label.clone(),
        }
    }

    /// `text` indented `depth` levels and cut to the width.
    fn line(&self, depth: usize, text: &str, node: Option<u64>) -> Line {
        let indented = format!("{}{text}", "  ".repeat(depth));
        Line {
            text: cut(&indented, self.width),
            node,
        }
    }

    /// Prints the nodes of `chain` the last line's chain does not share, each at its depth,
    /// so a line is never left under the wrong parent: a proc that has not printed yet, or
    /// one a parallel branch's lines moved away from.
    fn show(&mut self, chain: &[Option<u64>], out: &mut Vec<Line>) {
        let shared = chain
            .iter()
            .zip(&self.last)
            .take_while(|(a, b)| a == b)
            .count();
        if shared == chain.len() {
            return;
        }
        for (depth, key) in chain.iter().enumerate().skip(shared) {
            if key.is_none() && self.root.is_empty() {
                continue;
            }
            let text = self.headline(*key);
            out.push(self.line(depth, &text, None));
        }
        self.last = chain.to_vec();
    }

    fn opened(&mut self, node: &TraceNode, out: &mut Vec<Line>) {
        // A node is never its own parent.
        let parent = node.parent.filter(|parent| *parent != node.id);
        self.nodes.insert(
            node.id,
            Entry {
                parent,
                kind: node.kind,
                label: fold(&node.label),
                detail: fold(&node.detail),
                held: None,
            },
        );
        if self.level == Level::Failures || !prints_on_open(node.kind) {
            return;
        }
        let mut chain = self.chain(self.owner(parent));
        self.show(&chain, out);
        let text = self.headline(Some(node.id));
        out.push(self.line(chain.len(), &text, None));
        chain.push(Some(node.id));
        self.last = chain;
    }

    fn said(&mut self, parent: Option<u64>, text: &str, out: &mut Vec<Line>) {
        if self.level == Level::Failures {
            return;
        }
        let chain = self.chain(self.owner(parent));
        let mut shown = false;
        for raw in text.lines() {
            let body = fold(raw.trim_end());
            if body.trim().is_empty() {
                continue;
            }
            if !shown {
                self.show(&chain, out);
                shown = true;
            }
            out.push(self.line(chain.len(), &body, parent));
        }
    }

    fn failed(&mut self, id: Option<u64>, error: &str, out: &mut Vec<Line>) {
        let id = id.filter(|id| self.nodes.contains_key(id));
        let error = fold(error);
        // An agent's failure is said by its end line.
        if let Some(entry) = id.and_then(|id| self.nodes.get_mut(&id)) {
            if entry.kind == NodeKind::Agent {
                entry.held = Some(error);
                return;
            }
        }
        let owner = self.owner(id);
        if self.level == Level::Failures {
            let shown = owner
                .and_then(|owner| self.nodes.get(&owner))
                .is_some_and(|entry| !matches!(entry.kind, NodeKind::Workflow | NodeKind::Tool));
            if !shown {
                return;
            }
        }
        let chain = self.chain(owner);
        self.show(&chain, out);
        let label = self.label(owner);
        let is_command = owner
            .and_then(|owner| self.nodes.get(&owner))
            .is_some_and(|entry| entry.kind == NodeKind::Cmd);
        // A command line is named whole: its own parentheses are not a call's.
        let step = if is_command { label } else { step_name(label) };
        out.push(self.line(chain.len(), &format!("✗ {step} failed: {error}"), None));
    }

    fn closed(&mut self, id: u64, status: NodeStatus, usage: &Usage, out: &mut Vec<Line>) {
        let Some(entry) = self.nodes.get(&id) else {
            return;
        };
        if entry.kind != NodeKind::Agent {
            // A step with nothing beneath it is done with.
            if matches!(
                entry.kind,
                NodeKind::Cmd | NodeKind::Http | NodeKind::Lifecycle
            ) {
                self.nodes.remove(&id);
            }
            return;
        }
        let failed = matches!(status, NodeStatus::Failed | NodeStatus::Killed);
        if self.level == Level::Failures && !failed {
            return;
        }
        let name = entry.label.clone();
        let held = entry.held.clone();
        let parents = self.chain(self.owner(entry.parent));
        let mut chain = parents.clone();
        if self.level == Level::Failures {
            // Nothing printed when it opened, so its own line comes first.
            chain.push(Some(id));
        }
        self.show(&chain, out);
        let end = if failed {
            let after = format!("failed after {}", duration_text(usage.elapsed_ms));
            match held {
                Some(error) => format!("{after}: {error}"),
                None => after,
            }
        } else {
            usage.done()
        };
        out.push(self.line(parents.len(), &format!("{name}  {end}"), None));
    }
}

/// What a node's `Closed` event says it took and spent.
struct Usage {
    elapsed_ms: u64,
    cost: Option<f64>,
    turns: Option<u32>,
    tokens: Option<u64>,
}

impl Usage {
    /// `done in 3.9s, 2 turns, 16.5k tokens, $0.13`, with only the figures the event carries.
    fn done(&self) -> String {
        let mut parts = vec![format!("done in {}", duration_text(self.elapsed_ms))];
        parts.extend(self.turns.map(|turns| format!("{turns} turns")));
        parts.extend(
            self.tokens
                .map(|tokens| format!("{} tokens", token_text(tokens))),
        );
        parts.extend(self.cost.map(|cost| format!("${cost:.2}")));
        parts.join(", ")
    }
}

/// The step a `✗` line names for a call or a proc: the label up to its first `(`, `net.post`
/// for `net.post("…")`, else the whole label.
fn step_name(label: &str) -> &str {
    let name = label.split('(').next().unwrap_or(label).trim_end();
    if name.is_empty() {
        label
    } else {
        name
    }
}

/// `text` with each newline, carriage return and tab a space, so it is one physical line.
fn fold(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// `text` cut to `width` display columns, ending in `…` when cut; a wide character that
/// would straddle the edge is dropped.
fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let budget = width.saturating_sub(1);
    let mut kept = String::new();
    let mut used = 0;
    for c in text.chars() {
        let columns = c.width().unwrap_or(0);
        if used + columns > budget {
            break;
        }
        used += columns;
        kept.push(c);
    }
    kept.push('…');
    kept
}

/// A span by magnitude: `3.9s` under ten seconds, `12s` under a minute, `4m12s` under an
/// hour, `1h3m` after.
fn duration_text(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 10 {
        let tenths = ms / 100;
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, secs % 3600 / 60)
    }
}

/// A token count: as is under a thousand, then `16.5k` and `1.2M` with one decimal and no
/// trailing `.0`.
fn token_text(tokens: u64) -> String {
    /// `tenths` tenths of a unit, `16.5` or `2`.
    fn tenths_text(tenths: u64) -> String {
        if tenths.is_multiple_of(10) {
            (tenths / 10).to_string()
        } else {
            format!("{}.{}", tenths / 10, tenths % 10)
        }
    }
    if tokens < 1000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        let tenths = (tokens + 50) / 100;
        // 999.95k rounds to a thousand: written as the million it is.
        return if tenths < 10_000 {
            format!("{}k", tenths_text(tenths))
        } else {
            "1M".to_owned()
        };
    }
    format!("{}M", tenths_text(tokens.saturating_add(50_000) / 100_000))
}

/// The lines a finished run's `events` print at [`Level::Every`] under the run's `root` line,
/// cut at `width`: what a [`Narrator`] wrote as the run happened.
#[must_use]
pub fn replay(events: &[TraceEvent], root: &str, width: usize) -> Vec<String> {
    let mut tree = Tree::new(root, Level::Every, width);
    events
        .iter()
        .flat_map(|event| tree.render(event))
        .map(|line| line.text)
        .collect()
}

/// A [`TraceSink`] that narrates each event and then passes it on: the lines it prints are
/// written on its [`Narration`]'s sink, each as the prefix, the text and a newline.
pub struct Narrator {
    inner: Arc<dyn TraceSink>,
    narration: Narration,
    tree: Mutex<Tree>,
}

impl std::fmt::Debug for Narrator {
    /// The narration and the tree; the inner sink is not `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Narrator")
            .field("narration", &self.narration)
            .field("tree", &self.tree)
            .finish_non_exhaustive()
    }
}

impl Narrator {
    /// A narrator of the run whose root line is `root`, forwarding every event to `inner`.
    #[must_use]
    pub fn new(inner: Arc<dyn TraceSink>, narration: Narration, root: impl Into<String>) -> Self {
        let tree = Tree::new(root, narration.level, narration.width);
        Self {
            inner,
            narration,
            tree: Mutex::new(tree),
        }
    }
}

impl TraceSink for Narrator {
    /// Renders and writes under one lock, so the lines of two events never interleave, and
    /// forwards the event within it, so the sinks beyond see the order the lines were
    /// printed in.
    fn emit(&self, ev: TraceEvent) {
        let mut tree = lock(&self.tree);
        for line in tree.render(&ev) {
            let prefix = &self.narration.prefix;
            let mut bytes = Vec::with_capacity(prefix.len() + line.text.len() + 1);
            bytes.extend_from_slice(prefix);
            bytes.extend_from_slice(line.text.as_bytes());
            bytes.push(b'\n');
            self.narration
                .sink
                .write_line_tagged(LogStream::Stderr, &bytes, line.node);
        }
        self.inner.emit(ev);
    }
}

/// Renders a measured span by magnitude: `5ms`, `7.23s`, `2m48s`, `1h3m`.
#[must_use]
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        return format!("{}ms", d.as_millis());
    }
    if secs < 60 {
        return format!("{:.2}s", d.as_secs_f64());
    }
    if secs < 3600 {
        return format!("{}m{}s", secs / 60, secs % 60);
    }
    format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
}

/// The conventional name of POSIX signal `sig`, `SIGTERM`, or `SIG{n}` when unmapped, so
/// a signalled exit names the real signal.
#[must_use]
pub fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        3 => "SIGQUIT".to_owned(),
        6 => "SIGABRT".to_owned(),
        9 => "SIGKILL".to_owned(),
        13 => "SIGPIPE".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logclock::StampTime;
    use crate::testutil::RecordingSink;

    /// A duration renders in the largest unit that keeps the number small.
    #[test]
    fn format_duration_by_magnitude() {
        assert_eq!(format_duration(Duration::from_millis(5)), "5ms");
        assert_eq!(format_duration(Duration::ZERO), "0ms");
        assert_eq!(format_duration(Duration::from_millis(7230)), "7.23s");
        assert_eq!(format_duration(Duration::from_secs(168)), "2m48s");
        assert_eq!(format_duration(Duration::from_mins(63)), "1h3m");
    }

    /// A signal renders its conventional name; an unmapped one is `SIG{n}`,
    /// never a fabricated name. The whole mapped table is pinned — a missing arm would
    /// silently degrade to the `SIG{n}` fallback, which reads plausible and is exactly
    /// the failure the "never invents a name" contract is about.
    #[test]
    fn signal_name_is_truthful() {
        for (sig, name) in [
            (1, "SIGHUP"),
            (2, "SIGINT"),
            (3, "SIGQUIT"),
            (6, "SIGABRT"),
            (9, "SIGKILL"),
            (13, "SIGPIPE"),
            (15, "SIGTERM"),
        ] {
            assert_eq!(signal_name(sig), name, "signal {sig}");
        }
        // Unmapped numbers fall back to the numeric form rather than borrowing a
        // neighbour's name: an in-range gap, a real-time signal, the boundaries, and a
        // nonsense value a `WEXITSTATUS`-style decode could hand us.
        for sig in [0, 4, 14, 16, 31, 34, 64, 255, -1, i32::MAX] {
            assert_eq!(signal_name(sig), format!("SIG{sig}"), "signal {sig}");
        }
    }

    const ROOT: &str = "on_run(ENG-12)";

    fn open(id: u64, parent: Option<u64>, kind: NodeKind, label: &str, detail: &str) -> TraceEvent {
        TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label: label.to_owned(),
                detail: detail.to_owned(),
            },
            at: StampTime {
                year: 2026,
                month: 6,
                day: 26,
                hour: 17,
                minute: 42,
                second: 9,
                millis: 123,
            },
        }
    }

    fn close(id: u64, status: NodeStatus) -> TraceEvent {
        spent(id, status, 0, None, None, None)
    }

    fn spent(
        id: u64,
        status: NodeStatus,
        elapsed_ms: u64,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) -> TraceEvent {
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: None,
            cost,
            turns,
            tokens,
        }
    }

    fn said(parent: Option<u64>, text: &str) -> TraceEvent {
        TraceEvent::Said {
            parent,
            text: text.to_owned(),
        }
    }

    fn failed(id: Option<u64>, error: &str) -> TraceEvent {
        TraceEvent::Failed {
            id,
            error: error.to_owned(),
        }
    }

    fn relabel(id: u64, label: &str) -> TraceEvent {
        TraceEvent::Relabeled {
            id,
            label: label.to_owned(),
        }
    }

    /// One run that holds every shape the renderer has a rule for: nested procs with wide,
    /// quoted and newline arguments, a silent scope and a silent proc, a `$` line, an exec, a
    /// git call over its command, a net failure, an agent whose text spans lines, blank lines
    /// and unicode, nested tools, usage with and without each figure, a failed and a killed
    /// agent, two parallel branches whose lines interleave, a root fault and a line wider
    /// than the cut.
    fn run() -> Vec<TraceEvent> {
        use NodeKind::{Agent, Call, Cmd, Http, Parallel, Sandbox, Sleep, Tool, Workflow};
        use NodeStatus::{Failed, Killed, Ok};
        let mut events = vec![
            open(
                1,
                None,
                Workflow,
                "develop(\"日本\", \"it's\", \"a\nb\tc\")",
                "",
            ),
            open(2, Some(1), Sandbox, "with sandbox(\"strict\")", ""),
            open(3, Some(2), Workflow, "build()", ""),
            open(4, Some(3), Cmd, "cargo test 2>&1", ""),
            failed(Some(4), "exit status 101"),
            close(4, Failed),
            open(5, Some(3), Cmd, "git status --short", "exec"),
            close(5, Ok),
            close(3, Failed),
            failed(Some(2), "cannot confine: no landlock"),
            close(2, Failed),
            // A proc that only sleeps prints nothing.
            open(6, Some(1), Workflow, "quiet()", ""),
            open(7, Some(6), Sleep, "sleep 5s", ""),
            close(7, Ok),
            close(6, Ok),
            open(8, Some(1), Call, "git.push(\"origin\", \"afk-12\")", ""),
            open(
                9,
                Some(8),
                Cmd,
                "git push --end-of-options 'origin' 'afk-12'",
                "",
            ),
            failed(Some(9), "exit status 1"),
            close(9, Failed),
            close(8, Failed),
            open(
                10,
                Some(1),
                Http,
                "net.post(\"https://api.example/v1\", {…})",
                "",
            ),
            relabel(10, "net.post(\"https://api.example/v1\", {…}) 401"),
            failed(Some(10), "HTTP 401"),
            close(10, Failed),
            open(11, Some(1), Agent, "builder", "Fix the build…"),
            said(Some(11), "Looking at it\n\n  the 日本語 file\r\nok"),
            open(12, Some(11), Tool, "Task", "explore"),
            open(13, Some(12), Tool, "Read", "src/main.rs"),
            close(13, Ok),
            said(Some(12), "found it\n"),
            close(12, Ok),
            open(14, Some(11), Tool, "Bash", "cargo test"),
            close(14, Ok),
            spent(11, Ok, 252_000, Some(31), Some(1_200_000), Some(3.4)),
            open(15, Some(1), Agent, "a2", ""),
            spent(15, Ok, 900, None, Some(999), None),
            open(16, Some(1), Agent, "a3", "Short"),
            spent(16, Ok, 12_000, Some(1), None, Some(0.004)),
            open(17, Some(1), Agent, "a4", ""),
            spent(17, Ok, 3_600_000, None, Some(16_499), Some(0.126)),
            open(18, Some(1), Agent, "a5", ""),
            spent(18, Ok, 60_000, None, None, None),
            open(19, Some(1), Agent, "fixer", "Do it"),
            failed(Some(19), "no reply: boom\nline2"),
            spent(19, Failed, 12_000, None, None, None),
            open(20, Some(1), Agent, "slow", "Wait"),
            failed(Some(20), "timed out after 20ms"),
            spent(20, Killed, 20, None, None, None),
            open(21, Some(1), Agent, "mute", ""),
            spent(21, Failed, 75_000, None, None, None),
            open(22, Some(1), Parallel, "parallel", ""),
            open(23, Some(22), Parallel, "branch 1", ""),
            open(24, Some(22), Parallel, "branch 2", ""),
            open(25, Some(23), Workflow, "left()", ""),
            open(26, Some(24), Workflow, "right()", ""),
            open(27, Some(25), Cmd, "echo l1", ""),
            open(28, Some(26), Cmd, "echo r1", ""),
            open(29, Some(25), Cmd, "echo l2", ""),
            open(30, Some(26), Cmd, "echo r2", ""),
            close(30, Ok),
            close(29, Ok),
            open(31, Some(1), Workflow, "check(\"x\")", ""),
            failed(Some(31), "assertion"),
            close(31, Failed),
        ];
        // A command line keeps its own parentheses: they are not a call's.
        events.push(open(33, Some(1), Cmd, "echo \"$(git rev-parse HEAD)\"", ""));
        events.push(failed(Some(33), "exit status 1"));
        events.push(close(33, Failed));
        events.push(open(32, Some(1), Cmd, &"日本".repeat(35), ""));
        events.push(failed(None, "boom"));
        events.push(close(1, Failed));
        events
    }

    /// The lines of [`run`] at [`Level::Every`].
    fn every() -> Vec<String> {
        let wide = "日本".repeat(28);
        [
            "on_run(ENG-12)",
            "  develop(\"日本\", \"it's\", \"a b c\")",
            "    build()",
            "      $ cargo test 2>&1",
            "        ✗ cargo test 2>&1 failed: exit status 101",
            "      git status --short",
            "    ✗ develop failed: cannot confine: no landlock",
            "    git.push(\"origin\", \"afk-12\")",
            "      $ git push --end-of-options 'origin' 'afk-12'",
            "        ✗ git push --end-of-options 'origin' 'afk-12' failed: exit status 1",
            "    net.post(\"https://api.example/v1\", {…})",
            "      ✗ net.post failed: HTTP 401",
            "    builder  Fix the build…",
            "      Looking at it",
            "        the 日本語 file",
            "      ok",
            "      Task  explore",
            "        Read  src/main.rs",
            "        found it",
            "      Bash  cargo test",
            "    builder  done in 4m12s, 31 turns, 1.2M tokens, $3.40",
            "    a2",
            "    a2  done in 0.9s, 999 tokens",
            "    a3  Short",
            "    a3  done in 12s, 1 turns, $0.00",
            "    a4",
            "    a4  done in 1h0m, 16.5k tokens, $0.13",
            "    a5",
            "    a5  done in 1m0s",
            "    fixer  Do it",
            "    fixer  failed after 12s: no reply: boom line2",
            "    slow  Wait",
            "    slow  failed after 0.0s: timed out after 20ms",
            "    mute",
            "    mute  failed after 1m15s",
            "    left()",
            "      $ echo l1",
            "    right()",
            "      $ echo r1",
            "    left()",
            "      $ echo l2",
            "    right()",
            "      $ echo r2",
            "    check(\"x\")",
            "      ✗ check failed: assertion",
            "    $ echo \"$(git rev-parse HEAD)\"",
            "      ✗ echo \"$(git rev-parse HEAD)\" failed: exit status 1",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([
            format!("    $ {wide}…"),
            "  ✗ on_run failed: boom".to_owned(),
        ])
        .collect()
    }

    fn render_all(level: Level, width: usize) -> Vec<Line> {
        let mut tree = Tree::new(ROOT, level, width);
        run().iter().flat_map(|event| tree.render(event)).collect()
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.text.clone()).collect()
    }

    /// Every step prints as it opens, procs when something beneath them does, silent scopes
    /// and sleeps not at all, an agent's end line at the agent's own depth, and a wide line
    /// ends in `…` at the cut with the wide character that would straddle it dropped.
    #[test]
    fn every_step_prints_as_a_tree() {
        assert_eq!(texts(&render_all(Level::Every, 120)), every());
    }

    /// Only a failed step prints, with the lines above it: a proc's or the root's fault stays
    /// out, and so do a tool and an agent's text.
    #[test]
    fn failures_print_the_failed_steps_with_the_lines_above() {
        assert_eq!(
            texts(&render_all(Level::Failures, 120)),
            [
                "on_run(ENG-12)",
                "  develop(\"日本\", \"it's\", \"a b c\")",
                "    build()",
                "      $ cargo test 2>&1",
                "        ✗ cargo test 2>&1 failed: exit status 101",
                "    git.push(\"origin\", \"afk-12\")",
                "      $ git push --end-of-options 'origin' 'afk-12'",
                "        ✗ git push --end-of-options 'origin' 'afk-12' failed: exit status 1",
                "    net.post(\"https://api.example/v1\", {…}) 401",
                "      ✗ net.post failed: HTTP 401",
                "    fixer  Do it",
                "    fixer  failed after 12s: no reply: boom line2",
                "    slow  Wait",
                "    slow  failed after 0.0s: timed out after 20ms",
                "    mute",
                "    mute  failed after 1m15s",
                "    $ echo \"$(git rev-parse HEAD)\"",
                "      ✗ echo \"$(git rev-parse HEAD)\" failed: exit status 1",
            ]
        );
    }

    /// Only an agent's text carries a node tag, its parent's, so the run view shows it under
    /// that node; every other line is untagged.
    #[test]
    fn only_an_agents_text_is_tagged() {
        let tagged: Vec<(String, Option<u64>)> = render_all(Level::Every, 120)
            .into_iter()
            .filter(|line| line.node.is_some())
            .map(|line| (line.text, line.node))
            .collect();
        assert_eq!(
            tagged,
            [
                ("      Looking at it".to_owned(), Some(11)),
                ("        the 日本語 file".to_owned(), Some(11)),
                ("      ok".to_owned(), Some(11)),
                ("        found it".to_owned(), Some(12)),
            ]
        );
    }

    /// A narrow cut counts the indentation, never splits a wide character and always ends in
    /// `…`; a line that fits is whole.
    #[test]
    fn a_line_is_cut_by_display_width() {
        assert_eq!(cut("abcdef", 6), "abcdef");
        assert_eq!(cut("abcdefg", 6), "abcde…");
        assert_eq!(cut("日本語", 6), "日本語");
        assert_eq!(cut("日本語x", 6), "日本…");
        assert_eq!(cut("日本語日本語", 6), "日本…");
        assert_eq!(cut("日本語日本語", 7), "日本語…");
        assert_eq!(cut("anything", 0), "…");
        let lines = render_all(Level::Every, 12);
        assert!(
            lines.iter().all(|line| line.text.width() <= 12),
            "{lines:?}"
        );
        assert_eq!(lines[1].text, "  develop(\"…");
    }

    /// Each span and count at the edges of its form.
    #[test]
    fn numbers_take_their_forms_at_the_boundaries() {
        for (ms, text) in [
            (0, "0.0s"),
            (99, "0.0s"),
            (3_900, "3.9s"),
            (9_999, "9.9s"),
            (10_000, "10s"),
            (59_999, "59s"),
            (60_000, "1m0s"),
            (252_000, "4m12s"),
            (3_599_999, "59m59s"),
            (3_600_000, "1h0m"),
            (3_780_000, "1h3m"),
        ] {
            assert_eq!(duration_text(ms), text, "{ms}ms");
        }
        for (tokens, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1k"),
            (1_049, "1k"),
            (1_050, "1.1k"),
            (16_499, "16.5k"),
            (999_949, "999.9k"),
            (999_950, "1M"),
            (1_000_000, "1M"),
            (1_200_000, "1.2M"),
            (1_249_999, "1.2M"),
            (12_000_000, "12M"),
            (u64::MAX, "18446744073709.5M"),
        ] {
            assert_eq!(token_text(tokens), text, "{tokens} tokens");
        }
        let usage = Usage {
            elapsed_ms: 3_900,
            cost: Some(0.126),
            turns: Some(2),
            tokens: Some(16_499),
        };
        assert_eq!(usage.done(), "done in 3.9s, 2 turns, 16.5k tokens, $0.13");
    }

    /// No line holds what the tagged narration put there.
    #[test]
    fn no_line_holds_an_old_tag_word() {
        for line in every() {
            for banned in ["run_agent", "::", "prompt=", "StructuredOutput"] {
                assert!(!line.contains(banned), "{banned} in {line:?}");
            }
            assert!(
                !line
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w == "tok"),
                "{line:?}"
            );
        }
    }

    /// An event naming a node the tree never saw, or none, belongs to the root.
    #[test]
    fn an_unknown_node_belongs_to_the_root() {
        let events = [
            said(None, "hello"),
            said(Some(99), "from nowhere"),
            failed(Some(99), "gone"),
        ];
        assert_eq!(
            replay(&events, "main", 80),
            ["main", "  hello", "  from nowhere", "  ✗ main failed: gone"]
        );
    }

    /// A node that names itself its parent is a child of the root, rather than a loop.
    #[test]
    fn a_parent_cycle_ends() {
        let events = [
            open(1, Some(1), NodeKind::Cmd, "loop", ""),
            failed(Some(1), "x"),
        ];
        assert_eq!(
            replay(&events, "main", 80),
            ["main", "  $ loop", "    ✗ loop failed: x"]
        );
    }

    /// A recording trace sink standing in for what the narrator forwards to.
    struct Seen(Mutex<Vec<TraceEvent>>);

    impl TraceSink for Seen {
        fn emit(&self, ev: TraceEvent) {
            lock(&self.0).push(ev);
        }
    }

    /// A narrator writes exactly the lines `replay` renders, framed with the prefix and a
    /// newline on stderr, tags them as the tree does, and forwards every event to its inner
    /// sink in order.
    #[test]
    fn a_narrator_writes_what_replay_renders_and_forwards_every_event() {
        let written = RecordingSink::shared();
        let seen = Arc::new(Seen(Mutex::new(Vec::new())));
        let narrator = Narrator::new(
            Arc::clone(&seen) as Arc<dyn TraceSink>,
            Narration {
                sink: Arc::clone(&written) as Arc<dyn LogSink>,
                prefix: Arc::from(b"[svc] ".as_slice()),
                level: Level::Every,
                width: 120,
            },
            ROOT,
        );
        let events = run();
        for event in &events {
            narrator.emit(event.clone());
        }
        let expected = replay(&events, ROOT, 120);
        assert_eq!(expected, every());
        let records = written.records();
        assert!(records.iter().all(|r| r.stream == LogStream::Stderr));
        let lines: Vec<String> = records
            .iter()
            .map(|r| String::from_utf8_lossy(&r.line).into_owned())
            .collect();
        assert_eq!(
            lines,
            expected
                .iter()
                .map(|text| format!("[svc] {text}\n"))
                .collect::<Vec<_>>()
        );
        assert_eq!(*lock(&seen.0), events);
    }

    /// Each line is written before the event that printed it reaches the inner sink.
    #[test]
    fn a_narrator_writes_before_it_forwards() {
        struct Order(Arc<RecordingSink>, Mutex<Vec<usize>>);
        impl TraceSink for Order {
            fn emit(&self, _ev: TraceEvent) {
                lock(&self.1).push(self.0.records().len());
            }
        }
        let written = RecordingSink::shared();
        let order = Arc::new(Order(Arc::clone(&written), Mutex::new(Vec::new())));
        let narrator = Narrator::new(
            Arc::clone(&order) as Arc<dyn TraceSink>,
            Narration {
                sink: Arc::clone(&written) as Arc<dyn LogSink>,
                prefix: Arc::from(b"".as_slice()),
                level: Level::Every,
                width: 120,
            },
            "main",
        );
        narrator.emit(open(1, None, NodeKind::Cmd, "true", ""));
        narrator.emit(close(1, NodeStatus::Ok));
        // `main` and `$ true` are out before the open reaches the inner sink.
        assert_eq!(*lock(&order.1), [2, 2]);
    }
}
