//! The machine's membership of an organization on afkd's server: the credential file,
//! `<state dir>/cloud.json`, that `afk cloud join` writes, `afk cloud leave` removes, and the
//! daemon reads to know whether it runs its own files. It lives in the state directory and
//! never in a `.afk` file, readable by its owner alone. A joined daemon's link to the server,
//! [`LINK_PATH`], carries the [`Assignment`] it runs, each [`ServiceFrame`] that asks it to start,
//! stop or restart a service, each [`QueueCapacityFrame`] that asks it to set a queue's capacity
//! and each [`PluginUpdateFrame`] that asks it to update a plugin, and back the machine's
//! [`Report`] of each [`Problem`] it has, the [`Instances`] frame that holds each instance's
//! [`Line`], each run's [`TraceFrame`]s, the [`PluginsFrame`] of the version of each plugin its
//! configurations import, the [`CapacitiesFrame`] of the capacity each of their queues admits
//! now, and its [`AnswerFrame`] to each call, with the capacity a queue's lane holds now or the
//! versions a plugin moved between. The link's upgrade names the frames and the assignment keys
//! the daemon reads ([`READS_HEADER`]), and the server sends a key only to a link that names it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::num::NonZeroU32;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::{state_path, DefaultConfigPathError, CLOUD_FILENAME};
use crate::proto::TraceEvent;
use crate::verb::ControlVerb;

/// What the credential file holds: the server the machine joined, the organization and the
/// machine it is there, and the machine's credential, the bearer token every later request
/// carries.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership {
    /// The server's base URL, `https://app.afkd.sh` outside the tests.
    pub server: String,
    /// The organization's name, as its page's address spells it.
    pub organization: String,
    /// The machine's name, its hostname when it joined.
    pub machine: String,
    /// The machine's credential, `afk_machine_…`, which the server keeps only as a hash.
    pub credential: String,
}

// The credential is the machine's whole authority on the server.
impl fmt::Debug for Membership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Membership")
            .field("server", &self.server)
            .field("organization", &self.organization)
            .field("machine", &self.machine)
            .finish_non_exhaustive()
    }
}

/// The path of the WebSocket a joined daemon opens to its server, which pushes it an
/// [`Assignment`] on open and again whenever what it runs changes, a [`ServiceFrame`] for each
/// start, stop or restart it asks, a [`QueueCapacityFrame`] for each queue capacity it sets and a
/// [`PluginUpdateFrame`] for each plugin it updates, each if the upgrade's [`READS_HEADER`] named
/// it. The machine sends its [`Report`] and its [`Instances`] on each open and again whenever
/// either changes, a [`TraceFrame`] for each trace event of a run while the link is open, and an
/// [`AnswerFrame`] to each service, queue capacity or plugin update frame on the link that carried
/// it. On each open, right after its `Instances`, it sends the opening event of each step still
/// open in each run in flight, so the server knows where every run is without the events it
/// missed, then its [`PluginsFrame`], which it sends again whenever a version in it changes, then
/// its [`CapacitiesFrame`], which it sends again whenever a capacity in it changes.
pub const LINK_PATH: &str = "/api/machine/link";

/// The environment variable that replaces afkd's server for a join. Test-only, not an operator
/// knob: a join stores the server it used, so a leave and the daemon reach the same one.
pub const CLOUD_URL_ENV: &str = "AFKD_CLOUD_URL";

/// The close code the server ends a link with when its credential no longer names a machine.
pub const REFUSED_CLOSE: u16 = 4401;

/// The header of the link's upgrade request that names the frames and the assignment keys the
/// daemon reads beside its [`Assignment`]'s `configurations`, [`READ_NAMES`] joined by `", "`. The
/// server sends a link only the frames and keys it named, and a link that names none, as an afkd
/// before these frames, its assignment of `configurations` alone.
pub const READS_HEADER: &str = "afkd-reads";

/// The name of the [`ServiceFrame`], the frame's one key and its name in [`READS_HEADER`].
pub const SERVICE_FRAME: &str = "service";

/// The name of the [`QueueCapacityFrame`], the frame's one key and its name in [`READS_HEADER`].
pub const QUEUE_CAPACITY_FRAME: &str = "queue_capacity";

/// The name of the [`PluginUpdateFrame`], the frame's one key and its name in [`READS_HEADER`].
pub const PLUGIN_UPDATE_FRAME: &str = "plugin_update";

/// The name of the [`Assignment`]'s `unpooled` key, its name in [`READS_HEADER`]: sent only to a
/// link that named it.
pub const UNPOOLED_KEY: &str = "unpooled";

/// The frames and assignment keys this afkd reads beside its [`Assignment`]'s `configurations`,
/// by the names [`READS_HEADER`] gives them. A frame named here is parsed with
/// `deny_unknown_fields`, so a field added to one later needs a frame or key of a new name, which
/// an afkd that does not read it never names.
pub const READ_NAMES: &[&str] = &[
    SERVICE_FRAME,
    QUEUE_CAPACITY_FRAME,
    PLUGIN_UPDATE_FRAME,
    UNPOOLED_KEY,
];

/// The server asking a machine to start, stop or restart a service of a configuration, as one
/// text frame carries it: `{"service":{…}}`. Sent only to a link whose [`READS_HEADER`] named
/// [`SERVICE_FRAME`], and answered with an [`AnswerFrame`] of its id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceFrame {
    /// What the server asks.
    pub service: ServiceCall,
}

/// What a [`ServiceFrame`] asks: a verb done to the copies of one service of one configuration
/// that the machine runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCall {
    /// The server's own name for the call, which the answer carries back word for word.
    pub id: String,
    /// The configuration whose service it is, by its name.
    pub configuration: String,
    /// The service as the configuration declares it, `jobs.writer`, and not as the machine names
    /// it under the configuration.
    pub name: String,
    /// What to do to it.
    pub verb: ServiceVerb,
}

/// What a [`ServiceCall`] does to a service: one of the three operator verbs that change whether
/// it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceVerb {
    /// Arms it, as `afk start` does.
    Start,
    /// Parks it, its run in flight finishing first, as `afk stop` does.
    Stop,
    /// Drains it and arms it again, as `afk restart` does.
    Restart,
}

impl ServiceVerb {
    /// The operator verb this is, which the control socket takes.
    #[must_use]
    pub fn control(self) -> ControlVerb {
        match self {
            Self::Start => ControlVerb::Start,
            Self::Stop => ControlVerb::Stop,
            Self::Restart => ControlVerb::Restart,
        }
    }
}

/// The server asking a machine to set how many runs one of a configuration's queues admits at
/// once, as one text frame carries it: `{"queue_capacity":{…}}`. Sent only to a link whose
/// [`READS_HEADER`] named [`QUEUE_CAPACITY_FRAME`], and answered with an [`AnswerFrame`] of its
/// id, which carries the capacity the lane holds now when it was set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueCapacityFrame {
    /// What the server asks.
    pub queue_capacity: QueueCapacityCall,
}

/// What a [`QueueCapacityFrame`] asks: the capacity of one queue of one configuration, set on
/// this machine's lane of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueCapacityCall {
    /// The server's own name for the call, which the answer carries back word for word.
    pub id: String,
    /// The configuration whose queue it is, by its name.
    pub configuration: String,
    /// The queue as the configuration declares it, `jobs.heavy`, and not as the machine names
    /// its lane under the configuration.
    pub queue: String,
    /// How many runs the lane is to admit at once: the machine refuses one past its bound.
    pub capacity: u32,
}

/// The server asking a machine to update one plugin a configuration imports, as `afk update
/// <name>` does, as one text frame carries it: `{"plugin_update":{…}}`. Sent only to a link whose
/// [`READS_HEADER`] named [`PLUGIN_UPDATE_FRAME`], and answered with an [`AnswerFrame`] of its
/// id, which carries the version the machine holds now and, when the plugin moved, the one it
/// moved from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUpdateFrame {
    /// What the server asks.
    pub plugin_update: PluginUpdateCall,
}

/// What a [`PluginUpdateFrame`] asks: one plugin of one configuration, advanced from the source
/// it was installed from, and every configuration on the machine importing it read again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUpdateCall {
    /// The server's own name for the call, which the answer carries back word for word.
    pub id: String,
    /// The configuration that imports the plugin, by its name.
    pub configuration: String,
    /// The plugin as the configuration imports it, `@scope/leaf`.
    pub plugin: String,
}

/// What a machine tells its server of the plugins its configurations import, as one text frame
/// carries it whole: each configuration it is in, by name, with each plugin its files import, by
/// the name they import it by, and the version installed on the machine, as `afk plugins` shows
/// it, `null` for one not installed. A frame is the whole of it, never a change to the last one,
/// so the server takes it in place of the machine's last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginsFrame {
    /// Each configuration's plugins' versions, by the configuration's name, then the plugin's.
    pub plugins: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

/// What a machine tells its server of the queues its configurations run, as one text frame
/// carries it whole: each configuration it runs, by name, with each queue it declares, by the
/// name the configuration gives it, `jobs.heavy`, and the capacity the queue admits now, which a
/// server's call, `afk queue`, a service's `afkd.set_capacity` or a reload may have moved from
/// the declared one. A configuration with no queue holds `{}`. A frame is the whole of it, never
/// a change to the last one, so the server takes it in place of the machine's last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacitiesFrame {
    /// Each configuration's queues' capacities, by the configuration's name, then the queue's.
    pub capacities: BTreeMap<String, BTreeMap<String, u32>>,
}

/// A machine's answer to a call of its server's, as one text frame carries it:
/// `{"answer":{"id":…,"done":…}}` or `{"answer":{"id":…,"refused":…}}`, on a done answer to a
/// [`QueueCapacityFrame`] `{"answer":{"id":…,"done":…,"capacity":…}}`, and on a done answer to a
/// [`PluginUpdateFrame`] `{"answer":{"id":…,"done":…,"from":…,"version":…}}`, `from` only when the
/// plugin moved. The machine writes it and never reads one, so it serializes only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnswerFrame {
    /// The answer.
    pub answer: Answer,
}

/// The answer to one call: its id, then what the machine said of it, then the capacity a queue
/// capacity call left its lane at, then the versions a plugin update moved between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Answer {
    /// The call's id, as its frame held it.
    pub id: String,
    /// Whether the machine did as asked, and the line that says what it did or why not.
    #[serde(flatten)]
    pub said: Said,
    /// The capacity the lane holds now, on a done answer to a [`QueueCapacityFrame`]; absent
    /// from every other answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u32>,
    /// The version the plugin moved from, on a done answer to a [`PluginUpdateFrame`] that moved
    /// it; absent from every other answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The version of the plugin installed now, on a done answer to a [`PluginUpdateFrame`];
    /// absent from every other answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// What a machine said of a call: written as the answer's `done` or `refused` key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Said {
    /// It did as asked, or found it so already; the line says which.
    Done(String),
    /// It did not, and why.
    Refused(String),
}

/// What a machine runs, as one link frame carries it whole: the configurations it is in, each
/// with its files, its live machines and the copies its other machines run, and whether its
/// organization is not paid for. A frame is the whole assignment, never a change to the last one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    /// Each configuration the machine is in, by its name. Empty for a machine in no
    /// configuration.
    pub configurations: BTreeMap<String, Configuration>,
    /// The organization is not paid for, so the machine runs nothing until it is: a frame that
    /// says so is read as one of no configuration, whatever its configurations hold. Absent
    /// while it is paid for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpaid: bool,
    /// The machine is in none of the organization's pools, so it runs nothing until it is added
    /// to one: a frame that says so is read as one of no configuration, whatever its
    /// configurations hold. Absent while it is in a pool. Sent only to a link whose
    /// [`READS_HEADER`] named [`UNPOOLED_KEY`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpooled: bool,
}

/// One configuration as a machine's frame carries it: its files, this machine's id, the ids of
/// the configuration's live machines, and the copies its other machines run now. A machine
/// stays live for 10 minutes after its link closes, as the server counts it. Each service of
/// `instances n(N)` is placed on the live machine its name scores highest with, and starts
/// there only once no other machine runs it; a service of `instances on({…})` is placed by the
/// machine's name instead, which the machine knows from its membership.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configuration {
    /// The configuration's files, keyed by their `/`-separated path from its root, whose entry
    /// is `daemon.afk`.
    pub files: BTreeMap<String, String>,
    /// This machine's id, as `machines` names it.
    pub machine: String,
    /// The ids of the configuration's live machines, this one among them.
    pub machines: BTreeSet<String>,
    /// The copies the configuration's other machines run now, by the name the service has
    /// before its configuration's (`builder.2`, `triage`).
    pub elsewhere: BTreeSet<String>,
}

// A config's text would bury a log line; its paths and sizes say which config it is.
impl fmt::Debug for Configuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sizes: BTreeMap<&str, usize> = self
            .files
            .iter()
            .map(|(path, text)| (path.as_str(), text.len()))
            .collect();
        f.debug_struct("Configuration")
            .field("files", &sizes)
            .field("machine", &self.machine)
            .field("machines", &self.machines)
            .field("elsewhere", &self.elsewhere)
            .finish()
    }
}

/// What a machine tells its server over the link, as one text frame carries it whole: every
/// [`Problem`] it has now, newest first, none when nothing is wrong. A frame is the whole list,
/// never a change to the last one, so the server takes it in place of the machine's last and
/// shows it on the machine's rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// What is wrong on the machine now, newest first.
    pub problems: Vec<Problem>,
}

/// One thing wrong on a machine now: what kind it is, since when, its one-line title, the lines
/// that say more, and what it is of. The machine words every part; the server and `afk cloud`
/// show them as they come.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Problem {
    /// What kind of problem it is.
    pub kind: ProblemKind,
    /// Since when it is wrong (epoch ms, the machine's clock).
    pub at_ms: u64,
    /// Its title, one line: `The config of develop does not load`.
    pub what: String,
    /// What it says more, one line each, such as each finding of a config as `afk validate`
    /// heads it; empty when the title says it all.
    pub lines: Vec<String>,
    /// The configuration it is of; absent for a problem of the machine's own, its disk or its
    /// daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<String>,
    /// The service of a failed run, as its configuration names it; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// The instance of a failed run, by its name under its configuration; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// The id of a failed run, its run dir's name, which `afk trace <service>/<run>` takes;
    /// absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The end of a failed run's output, its lines joined by newlines; absent otherwise, and
    /// in `status.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

/// What a [`Problem`] is of, and so when it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProblemKind {
    /// A configuration's config does not load or does not run; it goes once a save of it loads.
    Config,
    /// A plugin a configuration imports cannot be installed; it goes once it installs.
    Plugin,
    /// A run failed or its service crashed; it goes once a run of the instance ends ok.
    Run,
    /// The disk that holds the runs is nearly full; it goes once it has room.
    Disk,
    /// The daemon logged an error; it goes when the machine restarts.
    Daemon,
}

/// What every instance a machine runs is doing, as one text frame carries it whole: each
/// configuration it runs, by name, with the line of each of its instances there, by the name the
/// instance has under its configuration (`builder.0`, `triage`). A frame is the whole of it,
/// never a change to the last one, so the server takes it in place of the machine's last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instances {
    /// Each configuration's instances' lines, by the configuration's name, then the instance's.
    pub instances: BTreeMap<String, BTreeMap<String, Line>>,
}

/// One instance's line: whether it runs, waits or idles, the issue its run works on, since when,
/// and, while it idles after a failed run, how many failed in a row and when its trigger tries
/// next, and the N of the pool it is a copy of, when it is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    /// What the instance is doing.
    pub state: LineState,
    /// The queue a waiting instance waits for, as its configuration names it; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// The issue its run works on, when its trigger claimed one; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<Issue>,
    /// Since when (epoch ms, the machine's clock): a run's start, a wait's start, or when it last
    /// went idle.
    pub since_ms: u64,
    /// How many of its runs in a row ended failed, while it idles after one; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failures: Option<NonZeroU32>,
    /// When its trigger next checks (epoch ms, the machine's clock), beside `failures` alone and
    /// once the trigger has said; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_ms: Option<u64>,
    /// The N of the `instances n(N)` pool this instance is a copy of, a pool over the whole
    /// configuration whose copies the server starts and stops on the machines, never past N;
    /// absent for every other instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<NonZeroU32>,
}

/// What an instance is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineState {
    /// No run of it is in flight.
    Idle,
    /// A run of it is in flight.
    Running,
    /// It waits for a place in a queue, before a run or in one.
    Waiting,
}

/// The issue a run works on: the item its trigger claimed, as the tracker names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    /// The tracker's own id for it, such as `ENG-123`.
    pub id: String,
    /// Its title, when the tracker sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One trace event of a run, as one text frame carries it: `{"trace":{…}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceFrame {
    /// The event, and whose run it is of.
    pub trace: InstanceTrace,
}

/// A run's trace event, as `afk top` is sent it, and the instance whose run it is of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceTrace {
    /// The configuration the instance is of.
    pub configuration: String,
    /// The instance, by its name under its configuration.
    pub instance: String,
    /// The node opened, closed or relabelled.
    pub event: TraceEvent,
}

/// Where a joined daemon's link to its server stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkState {
    /// The link is being opened for the first time.
    Connecting,
    /// The link is open.
    Connected,
    /// The link could not be opened or dropped, and is opened again after a pause.
    Waiting,
    /// The server refused the machine's credential.
    Refused,
}

/// What a joined daemon says of its link in `status.json`'s `cloud` block, which a daemon
/// running its own files leaves out. `afk cloud` reads it for its `Daemon` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudStatus {
    /// The server the machine joined, as the credential file holds it.
    pub server: String,
    /// Where the link stands.
    pub link: LinkState,
    /// The configurations whose configs the daemon runs, by name; empty for none.
    pub configurations: Vec<String>,
    /// How many live machines each configuration it runs has, this one among them, by the
    /// configuration's name.
    #[serde(default)]
    pub live_machines: BTreeMap<String, usize>,
    /// Whether the daemon has taken an assignment since it started: a frame the server sent, or
    /// none in its place once the server refused it or a reload came first; `false` until then.
    pub assigned: bool,
    /// Why the link is waiting, as the last failed open or drop said it.
    pub reason: Option<String>,
    /// When the link came to this state (epoch ms).
    pub since_ms: u64,
    /// Why the configs of the configurations the server last sent do not run, one line each,
    /// joined by `; `, a plugin that could not be installed named; `None` when they all run.
    #[serde(default)]
    pub fault: Option<String>,
    /// The plugins the configurations wait for before their configs load, while they install.
    #[serde(default)]
    pub installing: Option<CloudInstall>,
    /// The organization is not paid for, so the machine runs nothing until it is.
    #[serde(default)]
    pub unpaid: bool,
    /// The machine is in none of the organization's pools, so it runs nothing until it is added
    /// to one.
    #[serde(default)]
    pub unpooled: bool,
    /// What is wrong on the machine now, newest first, as its last [`Report`] holds it, each
    /// without its run's output.
    #[serde(default)]
    pub problems: Vec<Problem>,
}

/// The plugins a joined daemon installs before it loads the configurations' configs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudInstall {
    /// The configurations that import them, their names joined by `, `.
    pub configuration: String,
    /// Their names, `@scope/leaf`, as the configuration imports them.
    pub plugins: Vec<String>,
}

/// Why a server's address names no link.
#[derive(Debug, thiserror::Error)]
#[error("the server {server} is not an http:// or https:// address")]
pub struct LinkUrlError {
    /// The server's address as the credential file holds it.
    pub server: String,
}

/// The link's URL on `server`, a base URL as [`Membership::server`] holds it: `https` becomes
/// `wss`, `http` becomes `ws`, and [`LINK_PATH`] follows.
///
/// # Errors
///
/// Returns [`LinkUrlError`] when `server` is neither an `http://` nor an `https://` address.
pub fn link_url(server: &str) -> Result<String, LinkUrlError> {
    let base = server.trim_end_matches('/');
    let socket = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(LinkUrlError {
            server: server.to_owned(),
        });
    };
    Ok(format!("{socket}{LINK_PATH}"))
}

/// The warning for a `server` that is a plain `http://` address, which sends the credential and
/// the config unencrypted, as the one stderr line afkd prints before it talks to it; `None` for
/// any other address. The scheme is matched case-sensitively, as [`link_url`] matches it.
#[must_use]
pub fn plain_http_warning(server: &str) -> Option<String> {
    server.starts_with("http://").then(|| {
        format!(
            "afkd: {CLOUD_URL_ENV} is {server}: the credential and the config travel unencrypted"
        )
    })
}

/// Why the credential file could not be read. A file that is there and does not read is never
/// taken for no file: that would run the files of a machine meant to run an organization's
/// configurations.
#[derive(Debug, thiserror::Error)]
pub enum ReadMembershipError {
    /// The state directory that holds the file cannot be named.
    #[error(transparent)]
    NoStateDir(#[from] DefaultConfigPathError),
    /// The file is there and could not be read.
    #[error("cannot read afkd's credential file {}: {source}", path.display())]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// Why it could not be read.
        source: io::Error,
    },
    /// The file was read and is not a credential file.
    #[error("afkd's credential file {} does not parse: {source}", path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// Where and why it does not parse.
        source: serde_json::Error,
    },
}

impl ReadMembershipError {
    /// The file that could not be read, `None` when no state directory could be named.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::NoStateDir(_) => None,
            Self::Unreadable { path, .. } | Self::Malformed { path, .. } => Some(path),
        }
    }
}

/// The credential file's path, `<state dir>/cloud.json`.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the state directory cannot be named.
pub fn file_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(CLOUD_FILENAME)
}

/// The membership in the credential file, `None` when there is no file: the machine runs its
/// own files.
///
/// # Errors
///
/// Returns [`ReadMembershipError`] when the state directory cannot be named, or the file is
/// there and does not read as a membership.
pub fn read() -> Result<Option<Membership>, ReadMembershipError> {
    read_at(&file_path()?)
}

/// The membership in the credential file at `path`, `None` when there is none.
///
/// # Errors
///
/// Returns [`ReadMembershipError::Unreadable`] or [`ReadMembershipError::Malformed`] when the
/// file is there and does not read as a membership.
pub fn read_at(path: &Path) -> Result<Option<Membership>, ReadMembershipError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ReadMembershipError::Unreadable {
                path: path.to_owned(),
                source,
            })
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|source| ReadMembershipError::Malformed {
            path: path.to_owned(),
            source,
        })
}

/// Writes `membership` to the credential file at `path`, readable and writable by its owner
/// alone, creating its directory. The file is written beside it and renamed over it, so a
/// reader sees the old file or the new one, never half of one.
///
/// # Errors
///
/// Returns the I/O error that stopped the directory, the file or the rename.
pub fn write_at(path: &Path, membership: &Membership) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let name = path.file_name().map_or_else(
        || CLOUD_FILENAME.into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let staged = path.with_file_name(format!(".{name}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)?;
    // The mode above applies only to a file the open creates, and a stale one may be left.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut text = serde_json::to_string_pretty(membership).map_err(io::Error::other)?;
    text.push('\n');
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&staged, path)
}

/// Removes the credential file at `path`: `true` when there was one.
///
/// # Errors
///
/// Returns the I/O error that stopped the removal of a file that is there.
pub fn remove_at(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A membership with a non-ASCII organization and machine, and a credential shaped as the
    /// server mints one.
    fn membership() -> Membership {
        Membership {
            server: "https://app.afkd.sh".to_owned(),
            organization: "acme".to_owned(),
            machine: "orbit-日本".to_owned(),
            credential: "afk_machine_Qm9vZ2xlIGlzIG5vdCBhIGNyZWRlbnRpYWwgYXQgYWxs".to_owned(),
        }
    }

    #[test]
    fn a_membership_round_trips_through_its_file_owned_by_its_owner_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = home.path().join("state").join(CLOUD_FILENAME);
        assert!(
            read_at(&path).unwrap().is_none(),
            "no file reads as no membership"
        );
        assert!(
            !remove_at(&path).unwrap(),
            "removing no file removes nothing"
        );

        write_at(&path, &membership()).unwrap();
        assert_eq!(read_at(&path).unwrap(), Some(membership()));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the credential file is its owner's alone");

        // A second write replaces the first and leaves no staged file behind.
        let moved = Membership {
            organization: "afkd-sh".to_owned(),
            ..membership()
        };
        write_at(&path, &moved).unwrap();
        assert_eq!(read_at(&path).unwrap(), Some(moved));
        let left: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [CLOUD_FILENAME], "only the credential file is left");

        assert!(remove_at(&path).unwrap(), "the file was there to remove");
        assert!(
            read_at(&path).unwrap().is_none(),
            "a removed file reads as none"
        );
    }

    #[test]
    fn a_file_that_does_not_read_is_an_error_naming_it_never_no_membership() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = home.path().join(CLOUD_FILENAME);
        for text in ["{", "", "[]", "{\"server\": \"https://app.afkd.sh\"}"] {
            fs::write(&path, text).unwrap();
            let err = read_at(&path).unwrap_err();
            assert!(
                matches!(err, ReadMembershipError::Malformed { .. }),
                "{text:?}: {err:?}"
            );
            assert_eq!(err.path(), Some(path.as_path()), "{text:?}");
            assert!(
                err.to_string().contains(&path.display().to_string()),
                "{text:?}: {err}"
            );
        }

        // A directory where the file should be is there and cannot be read.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let err = read_at(&path).unwrap_err();
        assert!(
            matches!(err, ReadMembershipError::Unreadable { .. }),
            "{err:?}"
        );
        assert!(
            err.to_string().starts_with(&format!(
                "cannot read afkd's credential file {}: ",
                path.display()
            )),
            "{err}"
        );
    }

    /// The link frame as the server knows it, of two configurations, one of them
    /// named in non-ASCII: a nested non-ASCII path, non-ASCII text, a non-ASCII machine id, and
    /// a non-ASCII copy the other machine runs, each set sorted.
    const FRAME: &str = r#"{"configurations":{"develop":{"files":{"daemon.afk":"import \"jobs\"\n// 監視 — the configuration\n","ジョブ/jobs.afk":"// ジョブ\n"},"machine":"orbit-日本","machines":["nova","orbit-日本"],"elsewhere":["builder.1","トリアージ"]},"媒体 builds":{"files":{"daemon.afk":"// 運用\n"},"machine":"orbit-日本","machines":["orbit-日本"],"elsewhere":[]}}}"#;

    /// The names in `names`, as a set a frame carries.
    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    #[test]
    fn the_link_frame_parses_whole_and_debug_prints_no_file_text() {
        let frame: Assignment = serde_json::from_str(FRAME).unwrap();
        assert_eq!(
            frame.configurations.keys().collect::<Vec<_>>(),
            ["develop", "媒体 builds"]
        );
        let develop = &frame.configurations["develop"];
        assert_eq!(
            develop.files.get("daemon.afk").map(String::as_str),
            Some("import \"jobs\"\n// 監視 — the configuration\n")
        );
        assert_eq!(
            develop.files.get("ジョブ/jobs.afk").map(String::as_str),
            Some("// ジョブ\n")
        );
        assert_eq!(develop.machine, "orbit-日本");
        assert_eq!(develop.machines, set(&["nova", "orbit-日本"]));
        assert_eq!(develop.elsewhere, set(&["builder.1", "トリアージ"]));
        let builds = &frame.configurations["媒体 builds"];
        assert_eq!(
            builds.files.get("daemon.afk").map(String::as_str),
            Some("// 運用\n")
        );
        assert_eq!(builds.machine, "orbit-日本");
        assert_eq!(builds.machines, set(&["orbit-日本"]));
        assert!(builds.elsewhere.is_empty(), "{builds:?}");
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            FRAME,
            "the frame round-trips as the server sends it"
        );
        let shown = format!("{frame:?}");
        assert!(
            !shown.contains("監視") && !shown.contains("// ジョブ") && !shown.contains("運用"),
            "{shown}"
        );
        assert!(
            shown.contains(
                "\"develop\": Configuration { files: {\"daemon.afk\": 46, \"ジョブ/jobs.afk\": 13}, machine: \"orbit-日本\", machines: {\"nova\", \"orbit-日本\"}, elsewhere: {\"builder.1\", \"トリアージ\"} }"
            ),
            "{shown}"
        );
        assert!(
            shown.contains(
                "\"媒体 builds\": Configuration { files: {\"daemon.afk\": 10}, machine: \"orbit-日本\", machines: {\"orbit-日本\"}, elsewhere: {} }"
            ),
            "{shown}"
        );

        let none: Assignment = serde_json::from_str(r#"{"configurations":{}}"#).unwrap();
        assert_eq!(
            none,
            Assignment {
                configurations: BTreeMap::new(),
                unpaid: false,
                unpooled: false,
            }
        );
        assert!(
            serde_json::from_str::<Assignment>("{}").is_err(),
            "a frame without its configurations is not a whole assignment"
        );
        assert!(
            serde_json::from_str::<Assignment>(r#"{"limit":1,"configurations":{}}"#).is_err(),
            "a machine takes no run limit from its server"
        );
        assert!(
            serde_json::from_str::<Assignment>(
                r#"{"configuration":"develop","files":{"daemon.afk":"// 監視\n"}}"#
            )
            .is_err(),
            "a frame of one configuration's files alone is not one this machine reads"
        );
    }

    #[test]
    fn a_configuration_missing_any_of_its_four_fields_or_carrying_a_share_is_refused() {
        let whole = r#"{"files":{"daemon.afk":"// 監視\n"},"machine":"orbit-日本","machines":["orbit-日本"],"elsewhere":[]}"#;
        let frame =
            |configuration: &str| format!(r#"{{"configurations":{{"develop":{configuration}}}}}"#);
        assert!(
            serde_json::from_str::<Assignment>(&frame(whole)).is_ok(),
            "the four fields are a configuration"
        );
        let refused = [
            (
                whole.replace(r#""files":{"daemon.afk":"// 監視\n"},"#, ""),
                "missing field `files`",
            ),
            (
                whole.replace(r#""machine":"orbit-日本","#, ""),
                "missing field `machine`",
            ),
            (
                whole.replace(r#""machines":["orbit-日本"],"#, ""),
                "missing field `machines`",
            ),
            (
                whole.replace(r#","elsewhere":[]"#, ""),
                "missing field `elsewhere`",
            ),
            (
                whole.replace(
                    r#""elsewhere":[]"#,
                    r#""elsewhere":[],"share":{"index":0,"of":1}"#,
                ),
                "unknown field `share`",
            ),
            (
                r#"{"files":{"daemon.afk":"// 監視\n"},"share":{"index":0,"of":1}}"#.to_owned(),
                "unknown field `share`",
            ),
        ];
        for (configuration, why) in refused {
            let text = frame(&configuration);
            let err = serde_json::from_str::<Assignment>(&text).unwrap_err();
            assert!(err.to_string().contains(why), "{why}: {text}: {err}");
        }
    }

    /// The frame the server sends a machine of an organization not paid for.
    const UNPAID: &str = r#"{"configurations":{},"unpaid":true}"#;

    #[test]
    fn an_unpaid_frame_is_no_configuration_and_the_flag_is_absent_while_paid() {
        let unpaid: Assignment = serde_json::from_str(UNPAID).unwrap();
        assert_eq!(
            unpaid,
            Assignment {
                configurations: BTreeMap::new(),
                unpaid: true,
                unpooled: false,
            }
        );
        assert_eq!(
            serde_json::to_string(&unpaid).unwrap(),
            UNPAID,
            "the frame round-trips as the server sends it"
        );
        assert!(format!("{unpaid:?}").contains("unpaid: true"), "{unpaid:?}");

        // A paid frame carries no flag, and reads as paid.
        let paid: Assignment = serde_json::from_str(FRAME).unwrap();
        assert!(!paid.unpaid);
        assert!(
            !serde_json::to_string(&paid).unwrap().contains("unpaid"),
            "a paid frame says nothing of it"
        );

        // A block written before a daemon had it to say reads as paid for.
        let block: CloudStatus = serde_json::from_str(
            r#"{"server":"https://app.afkd.sh","link":"connected","configurations":[],"assigned":true,"reason":null,"since_ms":1762900000000,"fault":null,"installing":null}"#,
        )
        .unwrap();
        assert!(!block.unpaid);
        let unpaid = CloudStatus {
            unpaid: true,
            ..block
        };
        let text = serde_json::to_string(&unpaid).unwrap();
        assert!(
            text.ends_with(r#""installing":null,"unpaid":true,"unpooled":false,"problems":[]}"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<CloudStatus>(&text).unwrap(), unpaid);
    }

    /// The frame the server sends a machine in none of its organization's pools.
    const UNPOOLED: &str = r#"{"configurations":{},"unpooled":true}"#;

    #[test]
    fn an_unpooled_frame_is_no_configuration_and_the_flag_is_absent_while_pooled() {
        let unpooled: Assignment = serde_json::from_str(UNPOOLED).unwrap();
        assert_eq!(
            unpooled,
            Assignment {
                configurations: BTreeMap::new(),
                unpaid: false,
                unpooled: true,
            }
        );
        assert_eq!(
            serde_json::to_string(&unpooled).unwrap(),
            UNPOOLED,
            "the frame round-trips as the server sends it"
        );

        // A pooled frame carries no key, and reads as pooled.
        let pooled: Assignment = serde_json::from_str(FRAME).unwrap();
        assert!(!pooled.unpooled);
        assert!(
            !serde_json::to_string(&pooled).unwrap().contains("unpooled"),
            "a pooled frame says nothing of it"
        );

        // A block written before a daemon had it to say reads as pooled.
        let block: CloudStatus = serde_json::from_str(
            r#"{"server":"https://app.afkd.sh","link":"connected","configurations":[],"assigned":true,"reason":null,"since_ms":1762900000000,"fault":null,"installing":null,"unpaid":false}"#,
        )
        .unwrap();
        assert!(!block.unpooled);
    }

    #[test]
    fn a_cloud_block_without_a_fault_an_install_or_a_count_of_live_machines_reads_as_none() {
        // The block a daemon writes that has never had either to say.
        let block: CloudStatus = serde_json::from_str(
            r#"{"server":"https://app.afkd.sh","link":"connected","configurations":["媒体 builds","ops"],"assigned":true,"reason":null,"since_ms":1762900000000}"#,
        )
        .unwrap();
        assert_eq!(
            (block.fault, block.installing),
            (None, None),
            "the two fields default"
        );

        assert!(
            block.live_machines.is_empty(),
            "a block without counts of live machines names none"
        );

        let installing = CloudStatus {
            live_machines: BTreeMap::from([("媒体 builds".to_owned(), 3), ("ops".to_owned(), 1)]),
            fault: Some("媒体 builds does not run: plugin `@acme/jobs` could not be installed: no plugin named `@acme/jobs` is listed in the index at https://afkd.sh/plugins.json".to_owned()),
            installing: Some(CloudInstall {
                configuration: "媒体 builds".to_owned(),
                plugins: vec!["@acme/jobs".to_owned()],
            }),
            ..block
        };
        let text = serde_json::to_string(&installing).unwrap();
        assert!(
            text.contains(r#""live_machines":{"ops":1,"媒体 builds":3}"#),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<CloudStatus>(&text).unwrap(),
            installing
        );
    }

    /// A report as afkd.sh knows it: a configuration's two findings as `afk validate`
    /// heads them, a failed run with its run dir and the end of its output, and a disk nearly full,
    /// newest first, in quotes, wide glyphs and markup.
    const REPORT: &str = r#"{"problems":[{"kind":"config","at_ms":1762900007000,"what":"The config of develop does not load","lines":["daemon.afk:4:3: error: unknown setting `evry` — did you mean `every`?","jobs/ジョブ.afk:2:1: error: `<b>` is not a name"],"configuration":"develop"},{"kind":"run","at_ms":1762900005000,"what":"builder.0 failed twice","lines":["exit 1 in \"cargo test\""],"configuration":"develop","service":"builder","instance":"builder.0","run":"261117-152930-nightly-1","log":"[builder.0] $ cargo test\n監視 failed"},{"kind":"disk","at_ms":1762900000000,"what":"Disk is 94 % full","lines":["/srv/afkd/state has 11 GB left. A build stops when it runs out."]}]}"#;

    #[test]
    fn a_report_round_trips_its_problems_and_leaves_out_what_a_problem_is_not_of() {
        let report: Report = serde_json::from_str(REPORT).unwrap();
        let [config, run, disk] = report.problems.as_slice() else {
            panic!("{report:?}");
        };
        assert_eq!(config.kind, ProblemKind::Config);
        assert_eq!(
            config.lines[1],
            "jobs/ジョブ.afk:2:1: error: `<b>` is not a name"
        );
        assert_eq!(
            (
                config.service.as_deref(),
                config.run.as_deref(),
                config.log.as_deref()
            ),
            (None, None, None)
        );
        assert_eq!(
            (
                run.configuration.as_deref(),
                run.service.as_deref(),
                run.instance.as_deref(),
                run.run.as_deref()
            ),
            (
                Some("develop"),
                Some("builder"),
                Some("builder.0"),
                Some("261117-152930-nightly-1")
            )
        );
        assert_eq!(
            run.log.as_deref(),
            Some("[builder.0] $ cargo test\n監視 failed")
        );
        assert_eq!(
            (disk.kind, disk.configuration.as_deref()),
            (ProblemKind::Disk, None)
        );
        assert_eq!(
            serde_json::to_string(&report).unwrap(),
            REPORT,
            "the frame round-trips byte for byte"
        );
        assert_eq!(
            serde_json::to_string(&Report {
                problems: Vec::new()
            })
            .unwrap(),
            r#"{"problems":[]}"#,
            "nothing wrong is an empty list"
        );

        let refused = [
            (
                r#"{"fault":null}"#,
                "a fault line is not a list of problems",
            ),
            (
                r#"{"problems":[],"fault":null}"#,
                "a report with a key it does not have",
            ),
            (
                r#"{"problems":[{"kind":"worry","at_ms":1,"what":"x","lines":[]}]}"#,
                "a kind there is not",
            ),
            (
                r#"{"problems":[{"kind":"daemon","at_ms":1,"lines":[]}]}"#,
                "a problem without its title",
            ),
            (
                r#"{"problems":[{"kind":"daemon","at_ms":1,"what":"x","lines":[],"level":"error"}]}"#,
                "a problem with a key it does not have",
            ),
        ];
        for (text, what) in refused {
            assert!(
                serde_json::from_str::<Report>(text).is_err(),
                "{what}: {text}"
            );
        }
    }

    #[test]
    fn a_cloud_block_without_problems_reads_as_none() {
        let block: CloudStatus = serde_json::from_str(
            r#"{"server":"https://app.afkd.sh","link":"connected","configurations":[],"assigned":true,"reason":null,"since_ms":1762900000000,"fault":null,"installing":null,"unpaid":false}"#,
        )
        .unwrap();
        assert_eq!(block.problems, Vec::<Problem>::new());
        let report: Report = serde_json::from_str(REPORT).unwrap();
        let listed = CloudStatus {
            problems: report.problems,
            ..block
        };
        let text = serde_json::to_string(&listed).unwrap();
        assert_eq!(serde_json::from_str::<CloudStatus>(&text).unwrap(), listed);
    }

    /// A lines frame as afkd.sh knows it: a run on an issue whose title runs over two lines
    /// in quotes and wide glyphs, a wait before a run, an idle instance, and a run waiting mid-run
    /// on its issue in a configuration named past ASCII.
    const LINES: &str = r#"{"instances":{"develop":{"builder.0":{"state":"running","issue":{"id":"ENG-1718","title":"A machine's runs go over its link\nand ジョブ \"quoted\""},"since_ms":1762900000000},"builder.2":{"state":"waiting","queue":"heavy","since_ms":1762900005000},"triage":{"state":"idle","since_ms":1762899000000}},"媒体 builds":{"release":{"state":"waiting","queue":"重い","issue":{"id":"kanban:7"},"since_ms":1762900007000}}}}"#;

    /// Trace frames as afkd.sh knows them: a `$` line's node opening, and closing with its
    /// output's size.
    const TRACE: &str = r#"{"trace":{"configuration":"develop","instance":"builder.0","event":{"op":"opened","node":{"id":3,"parent":1,"kind":"cmd","label":"sh -c \"echo 監視 >> ticks\"","detail":"ジョブ"},"at":{"year":2026,"month":11,"day":13,"hour":14,"minute":5,"second":9,"millis":42}}}}"#;
    const TRACE_CLOSED: &str = r#"{"trace":{"configuration":"develop","instance":"builder.0","event":{"op":"closed","id":3,"status":"ok","elapsed_ms":120,"out":{"out":"lines","n":2}}}}"#;

    #[test]
    fn a_line_and_a_trace_frame_round_trip_with_a_multiline_non_ascii_title() {
        let lines: Instances = serde_json::from_str(LINES).unwrap();
        let develop = &lines.instances["develop"];
        assert_eq!(
            develop["builder.0"],
            Line {
                state: LineState::Running,
                queue: None,
                issue: Some(Issue {
                    id: "ENG-1718".to_owned(),
                    title: Some(
                        "A machine's runs go over its link\nand ジョブ \"quoted\"".to_owned()
                    ),
                }),
                since_ms: 1_762_900_000_000,
                failures: None,
                next_ms: None,
                pool: None,
            }
        );
        assert_eq!(develop["builder.2"].state, LineState::Waiting);
        assert_eq!(develop["builder.2"].queue.as_deref(), Some("heavy"));
        assert_eq!(
            develop["builder.2"].issue, None,
            "a wait before a run has no issue"
        );
        assert_eq!(develop["triage"].state, LineState::Idle);
        let release = &lines.instances["媒体 builds"]["release"];
        assert_eq!(release.queue.as_deref(), Some("重い"));
        assert_eq!(
            release.issue,
            Some(Issue {
                id: "kanban:7".to_owned(),
                title: None
            }),
            "an issue whose tracker sent no title"
        );
        assert_eq!(
            serde_json::to_string(&lines).unwrap(),
            LINES,
            "the frame round-trips byte for byte"
        );

        for text in [TRACE, TRACE_CLOSED] {
            let trace: TraceFrame = serde_json::from_str(text).unwrap();
            assert_eq!(trace.trace.configuration, "develop");
            assert_eq!(trace.trace.instance, "builder.0");
            assert_eq!(serde_json::to_string(&trace).unwrap(), text);
        }
        let opened: TraceFrame = serde_json::from_str(TRACE).unwrap();
        let TraceEvent::Opened { node, .. } = &opened.trace.event else {
            panic!("{opened:?}");
        };
        assert_eq!(node.label, "sh -c \"echo 監視 >> ticks\"");

        // Each frame is read as itself alone, so the server tells them apart by their key.
        assert!(serde_json::from_str::<Assignment>(LINES).is_err());
        assert!(serde_json::from_str::<TraceFrame>(LINES).is_err());
        assert!(serde_json::from_str::<Instances>(TRACE).is_err());
        assert!(
            serde_json::from_str::<Instances>(
                r#"{"instances":{"develop":{"builder.0":{"state":"busy","since_ms":1}}}}"#
            )
            .is_err(),
            "a state the line does not have"
        );
        assert!(
            serde_json::from_str::<Instances>(
                r#"{"instances":{"develop":{"builder.0":{"state":"idle"}}}}"#
            )
            .is_err(),
            "a line without its since"
        );
        assert_eq!(
            serde_json::to_string(&Instances {
                instances: BTreeMap::new()
            })
            .unwrap(),
            r#"{"instances":{}}"#,
            "a machine running no configuration has no line"
        );
        // A report is told apart from them by its key too.
        assert!(serde_json::from_str::<Report>(LINES).is_err());
        assert!(serde_json::from_str::<Instances>(r#"{"problems":[]}"#).is_err());
    }

    #[test]
    fn a_failed_lines_count_and_next_try_round_trip_and_a_count_of_none_is_refused() {
        const FAILED: &str = r#"{"instances":{"develop":{"triage":{"state":"idle","since_ms":1762899000000,"failures":2,"next_ms":1762902600000}}}}"#;
        let lines: Instances = serde_json::from_str(FAILED).unwrap();
        let triage = &lines.instances["develop"]["triage"];
        assert_eq!(triage.failures, NonZeroU32::new(2));
        assert_eq!(triage.next_ms, Some(1_762_902_600_000));
        assert_eq!(
            serde_json::to_string(&lines).unwrap(),
            FAILED,
            "the frame round-trips byte for byte"
        );
        assert!(
            serde_json::from_str::<Instances>(
                r#"{"instances":{"develop":{"triage":{"state":"idle","since_ms":1,"failures":0}}}}"#
            )
            .is_err(),
            "a line with no failure leaves the count out"
        );
        assert_eq!(
            serde_json::to_string(&Line {
                state: LineState::Idle,
                queue: None,
                issue: None,
                since_ms: 1_762_899_000_000,
                failures: None,
                next_ms: None,
                pool: None,
            })
            .unwrap(),
            r#"{"state":"idle","since_ms":1762899000000}"#,
            "a line without failures has neither field"
        );
    }

    #[test]
    fn a_pool_copys_line_carries_its_pool_n_and_any_other_has_no_key() {
        const POOLED: &str = r#"{"instances":{"develop":{"pool.2":{"state":"running","since_ms":1762899000000,"pool":3}}}}"#;
        let lines: Instances = serde_json::from_str(POOLED).unwrap();
        assert_eq!(
            lines.instances["develop"]["pool.2"].pool,
            NonZeroU32::new(3)
        );
        assert_eq!(
            serde_json::to_string(&lines).unwrap(),
            POOLED,
            "the frame round-trips byte for byte"
        );
        let plain = serde_json::to_string(&Line {
            state: LineState::Idle,
            queue: None,
            issue: None,
            since_ms: 1,
            failures: None,
            next_ms: None,
            pool: None,
        })
        .unwrap();
        assert!(!plain.contains("pool"), "{plain}");
        for pool in [r#""auto_per_config""#, "0", "-1", "2.5"] {
            let line = format!(r#"{{"state":"idle","since_ms":1,"pool":{pool}}}"#);
            assert!(
                serde_json::from_str::<Line>(&line).is_err(),
                "a pool that is no N of 1 or more: {pool}"
            );
        }
    }

    /// A service frame as afkd.sh knows it, a stop; a start and a restart differ only in
    /// their verb.
    const SERVICE: &str = r#"{"service":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","configuration":"develop","name":"jobs.writer","verb":"stop"}}"#;

    /// The two answers a machine sends, as afkd.sh knows them: a stop of two copies done,
    /// and a call refused for a name the machine runs no copy of.
    const DONE: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","done":"stopped (jobs.writer.0, jobs.writer.2)"}}"#;
    const REFUSED: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","refused":"this machine runs no copy of develop's wrtier"}}"#;

    #[test]
    fn a_service_frame_and_its_answers_are_the_links_literals() {
        assert_eq!(
            READ_NAMES.join(", "),
            "service, queue_capacity, plugin_update, unpooled",
            "the upgrade's header names the service, queue capacity and plugin update frames and the unpooled key"
        );
        assert_eq!(READS_HEADER, "afkd-reads");
        assert_eq!(UNPOOLED_KEY, "unpooled");
        for (word, verb) in [
            ("start", ServiceVerb::Start),
            ("stop", ServiceVerb::Stop),
            ("restart", ServiceVerb::Restart),
        ] {
            let text = SERVICE.replace(r#""verb":"stop""#, &format!(r#""verb":"{word}""#));
            let frame: ServiceFrame = serde_json::from_str(&text).unwrap();
            assert_eq!(
                frame,
                ServiceFrame {
                    service: ServiceCall {
                        id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1".to_owned(),
                        configuration: "develop".to_owned(),
                        name: "jobs.writer".to_owned(),
                        verb,
                    },
                }
            );
            assert_eq!(
                serde_json::to_string(&frame).unwrap(),
                text,
                "the frame round-trips byte for byte"
            );
            assert_eq!(verb.control().word(), word, "{verb:?} is `afk {word}`");
        }

        let refused = [
            (
                SERVICE.replace(r#""verb":"stop""#, r#""verb":"run""#),
                "a verb the frame does not carry",
            ),
            (
                SERVICE.replace(r#""verb":"stop""#, r#""verb":"Stop""#),
                "a verb spelt in capitals",
            ),
            (
                SERVICE.replace(r#""verb":"stop"}"#, r#""verb":"stop","queue":"heavy"}"#),
                "a field the call does not have",
            ),
            (
                SERVICE.replace("}}", r#"},"capacity":3}"#),
                "a key beside the call",
            ),
            (
                SERVICE.replace(r#","name":"jobs.writer""#, ""),
                "a call naming no service",
            ),
        ];
        for (text, what) in refused {
            assert!(
                serde_json::from_str::<ServiceFrame>(&text).is_err(),
                "{what}: {text}"
            );
        }

        // A service answer has no capacity, and so no `capacity` key.
        let answer = |said: Said| AnswerFrame {
            answer: Answer {
                id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1".to_owned(),
                said,
                capacity: None,
                from: None,
                version: None,
            },
        };
        assert_eq!(
            serde_json::to_string(&answer(Said::Done(
                "stopped (jobs.writer.0, jobs.writer.2)".to_owned()
            )))
            .unwrap(),
            DONE,
            "afkd.sh parses this frame"
        );
        assert_eq!(
            serde_json::to_string(&answer(Said::Refused(
                "this machine runs no copy of develop's wrtier".to_owned()
            )))
            .unwrap(),
            REFUSED,
            "afkd.sh parses this frame"
        );
        // A line past ASCII, with quotes and a line break, is escaped as any JSON string is.
        assert_eq!(
            serde_json::to_string(&answer(Said::Refused(
                "媒体 builds does not run: \"no\"\nplugin".to_owned()
            )))
            .unwrap(),
            r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","refused":"媒体 builds does not run: \"no\"\nplugin"}}"#
        );
    }

    /// A queue capacity frame as afkd.sh knows it: `develop`'s `heavy` to 3.
    const QUEUE_CAPACITY: &str = r#"{"queue_capacity":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","configuration":"develop","queue":"heavy","capacity":3}}"#;

    const ANSWER_CAPACITY: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","done":"capacity 3","capacity":3}}"#;

    /// The answer a machine sends when the configuration has no such queue on it, a misspelt
    /// `hevy`, with no capacity, as afkd.sh knows it.
    const ANSWER_NO_QUEUE: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","refused":"develop has no queue hevy on this machine"}}"#;

    #[test]
    fn a_queue_capacity_frame_and_its_answers_are_the_links_literals() {
        assert!(
            READ_NAMES.contains(&QUEUE_CAPACITY_FRAME),
            "the upgrade's header names the queue capacity frame"
        );
        assert_eq!(QUEUE_CAPACITY_FRAME, "queue_capacity");
        let call = |configuration: &str, queue: &str, capacity: u32| QueueCapacityFrame {
            queue_capacity: QueueCapacityCall {
                id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1".to_owned(),
                configuration: configuration.to_owned(),
                queue: queue.to_owned(),
                capacity,
            },
        };
        let frame: QueueCapacityFrame = serde_json::from_str(QUEUE_CAPACITY).unwrap();
        assert_eq!(frame, call("develop", "heavy", 3));
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            QUEUE_CAPACITY,
            "the frame round-trips byte for byte"
        );
        // Names past ASCII, a package's queue, and a capacity of 0, which pauses the lane, past
        // the bound and the largest number the frame carries: the machine judges the number.
        for (configuration, queue, capacity) in [
            ("媒体 builds", "ジョブ.heavy", 0),
            ("develop", "heavy", 33),
            ("develop", "heavy", u32::MAX),
        ] {
            let text = QUEUE_CAPACITY
                .replace(r#""develop""#, &format!(r#""{configuration}""#))
                .replace(r#""heavy""#, &format!(r#""{queue}""#))
                .replace(r#""capacity":3"#, &format!(r#""capacity":{capacity}"#));
            let read: QueueCapacityFrame = serde_json::from_str(&text).unwrap();
            assert_eq!(read, call(configuration, queue, capacity), "{text}");
            assert_eq!(serde_json::to_string(&read).unwrap(), text);
        }

        let refused = [
            (
                QUEUE_CAPACITY.replace(r#""capacity":3"#, r#""capacity":-1"#),
                "a negative capacity",
            ),
            (
                QUEUE_CAPACITY.replace(r#""capacity":3"#, r#""capacity":"3""#),
                "a capacity in a string",
            ),
            (
                QUEUE_CAPACITY.replace(r#""capacity":3"#, r#""capacity":3.5"#),
                "a fractional capacity",
            ),
            (
                QUEUE_CAPACITY.replace(r#""capacity":3"#, r#""capacity":4294967296"#),
                "a capacity past what the frame carries",
            ),
            (
                QUEUE_CAPACITY.replace(r#""capacity":3}"#, r#""capacity":3,"name":"jobs.writer"}"#),
                "a field the call does not have",
            ),
            (
                QUEUE_CAPACITY.replace("}}", r#"},"verb":"stop"}"#),
                "a key beside the call",
            ),
            (
                QUEUE_CAPACITY.replace(r#","queue":"heavy""#, ""),
                "a call naming no queue",
            ),
            (
                QUEUE_CAPACITY.replace(r#","capacity":3"#, ""),
                "a call naming no capacity",
            ),
        ];
        for (text, what) in refused {
            assert!(
                serde_json::from_str::<QueueCapacityFrame>(&text).is_err(),
                "{what}: {text}"
            );
        }

        let answer = |said: Said, capacity: Option<u32>| AnswerFrame {
            answer: Answer {
                id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1".to_owned(),
                said,
                capacity,
                from: None,
                version: None,
            },
        };
        assert_eq!(
            serde_json::to_string(&answer(Said::Done("capacity 3".to_owned()), Some(3))).unwrap(),
            ANSWER_CAPACITY,
            "afkd.sh parses this frame"
        );
        assert_eq!(
            serde_json::to_string(&answer(
                Said::Refused("develop has no queue hevy on this machine".to_owned()),
                None
            ))
            .unwrap(),
            ANSWER_NO_QUEUE,
            "afkd.sh parses this frame"
        );
    }

    /// A plugin update frame as afkd.sh knows it: `develop`'s `@acme/jobs`.
    const PLUGIN_UPDATE: &str = r#"{"plugin_update":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3","configuration":"develop","plugin":"@acme/jobs"}}"#;

    /// The three answers a machine sends to it, as afkd.sh knows them: a move, a plugin
    /// already current, and a new version that does not load the configuration.
    const ANSWER_MOVED: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3","done":"1.2.0 → 1.3.0","from":"1.2.0","version":"1.3.0"}}"#;
    const ANSWER_CURRENT: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3","done":"already current at 1.3.0","version":"1.3.0"}}"#;
    const ANSWER_KEPT: &str = r#"{"answer":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3","refused":"1.4.0 does not load develop: jobs/ジョブ.afk:3:1: error: \"packer\" is defined twice"}}"#;

    /// A plugins frame as afkd.sh knows it: `develop` imports two plugins, one of them not
    /// installed, and `媒体 builds` imports none.
    const PLUGINS: &str =
        r#"{"plugins":{"develop":{"@acme/jobs":"1.3.0","@acme/notes":null},"媒体 builds":{}}}"#;

    #[test]
    fn a_plugin_update_frame_its_answers_and_the_plugins_frame_are_the_links_literals() {
        assert!(
            READ_NAMES.contains(&PLUGIN_UPDATE_FRAME),
            "the upgrade's header names the plugin update frame"
        );
        assert_eq!(PLUGIN_UPDATE_FRAME, "plugin_update");
        let frame: PluginUpdateFrame = serde_json::from_str(PLUGIN_UPDATE).unwrap();
        assert_eq!(
            frame,
            PluginUpdateFrame {
                plugin_update: PluginUpdateCall {
                    id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3".to_owned(),
                    configuration: "develop".to_owned(),
                    plugin: "@acme/jobs".to_owned(),
                },
            }
        );
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            PLUGIN_UPDATE,
            "the frame round-trips byte for byte"
        );
        let past_ascii = PLUGIN_UPDATE
            .replace(r#""develop""#, r#""媒体 builds""#)
            .replace("@acme/jobs", "@acme/ジョブ");
        let read: PluginUpdateFrame = serde_json::from_str(&past_ascii).unwrap();
        assert_eq!(read.plugin_update.configuration, "媒体 builds");
        assert_eq!(read.plugin_update.plugin, "@acme/ジョブ");

        let refused = [
            (
                PLUGIN_UPDATE.replace(
                    r#""plugin":"@acme/jobs"}"#,
                    r#""plugin":"@acme/jobs","version":"1.3.0"}"#,
                ),
                "a version the server names",
            ),
            (
                PLUGIN_UPDATE.replace(
                    r#""plugin":"@acme/jobs"}"#,
                    r#""plugin":"@acme/jobs","source":"https://example.com/jobs.tar.gz"}"#,
                ),
                "a source the server names",
            ),
            (
                PLUGIN_UPDATE.replace("}}", r#"},"capacity":3}"#),
                "a key beside the call",
            ),
            (
                PLUGIN_UPDATE.replace(r#","plugin":"@acme/jobs""#, ""),
                "a call naming no plugin",
            ),
            (
                PLUGIN_UPDATE.replace(r#","configuration":"develop""#, ""),
                "a call naming no configuration",
            ),
        ];
        for (text, what) in refused {
            assert!(
                serde_json::from_str::<PluginUpdateFrame>(&text).is_err(),
                "{what}: {text}"
            );
        }

        let answer = |said: Said, from: Option<&str>, version: Option<&str>| AnswerFrame {
            answer: Answer {
                id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3".to_owned(),
                said,
                capacity: None,
                from: from.map(str::to_owned),
                version: version.map(str::to_owned),
            },
        };
        for (frame, text) in [
            (
                answer(
                    Said::Done("1.2.0 → 1.3.0".to_owned()),
                    Some("1.2.0"),
                    Some("1.3.0"),
                ),
                ANSWER_MOVED,
            ),
            (
                answer(
                    Said::Done("already current at 1.3.0".to_owned()),
                    None,
                    Some("1.3.0"),
                ),
                ANSWER_CURRENT,
            ),
            (
                answer(
                    Said::Refused(
                        "1.4.0 does not load develop: jobs/ジョブ.afk:3:1: error: \"packer\" is \
                         defined twice"
                            .to_owned(),
                    ),
                    None,
                    None,
                ),
                ANSWER_KEPT,
            ),
        ] {
            assert_eq!(
                serde_json::to_string(&frame).unwrap(),
                text,
                "afkd.sh parses this frame"
            );
        }

        let plugins: PluginsFrame = serde_json::from_str(PLUGINS).unwrap();
        assert_eq!(
            plugins.plugins["develop"],
            BTreeMap::from([
                ("@acme/jobs".to_owned(), Some("1.3.0".to_owned())),
                ("@acme/notes".to_owned(), None),
            ])
        );
        assert!(plugins.plugins["媒体 builds"].is_empty());
        assert_eq!(
            serde_json::to_string(&plugins).unwrap(),
            PLUGINS,
            "the frame round-trips byte for byte"
        );
        assert_eq!(
            serde_json::to_string(&PluginsFrame {
                plugins: BTreeMap::new()
            })
            .unwrap(),
            r#"{"plugins":{}}"#,
            "a machine in no configuration imports no plugin"
        );
        // Each frame is read as itself alone, so the server tells them apart by their key.
        assert!(serde_json::from_str::<PluginsFrame>(r#"{"problems":[]}"#).is_err());
        assert!(serde_json::from_str::<Report>(PLUGINS).is_err());
        assert!(serde_json::from_str::<Instances>(PLUGINS).is_err());
        assert!(
            serde_json::from_str::<PluginsFrame>(r#"{"plugins":{"develop":{"@acme/jobs":1}}}"#)
                .is_err(),
            "a version is a string"
        );
    }

    /// A capacities frame as afkd.sh knows it: `develop` runs two queues, one of them held
    /// at 1 below its declared capacity, and `媒体 builds` runs none.
    const CAPACITIES: &str =
        r#"{"capacities":{"develop":{"jobs.heavy":1,"light":1},"媒体 builds":{}}}"#;

    #[test]
    fn the_capacities_frame_is_the_links_literal() {
        let frame: CapacitiesFrame = serde_json::from_str(CAPACITIES).unwrap();
        assert_eq!(
            frame.capacities["develop"],
            BTreeMap::from([("jobs.heavy".to_owned(), 1), ("light".to_owned(), 1)])
        );
        assert!(frame.capacities["媒体 builds"].is_empty());
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            CAPACITIES,
            "the frame round-trips byte for byte"
        );
        let nothing: CapacitiesFrame = serde_json::from_str(r#"{"capacities":{}}"#).unwrap();
        assert!(
            nothing.capacities.is_empty(),
            "a machine running nothing runs no queue"
        );
        assert_eq!(
            serde_json::to_string(&nothing).unwrap(),
            r#"{"capacities":{}}"#
        );
        // Each frame is read as itself alone, so the server tells them apart by their key.
        assert!(serde_json::from_str::<CapacitiesFrame>(r#"{"problems":[]}"#).is_err());
        assert!(serde_json::from_str::<CapacitiesFrame>(PLUGINS).is_err());
        assert!(serde_json::from_str::<Report>(CAPACITIES).is_err());
        assert!(serde_json::from_str::<Instances>(CAPACITIES).is_err());
        assert!(serde_json::from_str::<PluginsFrame>(CAPACITIES).is_err());
        for (text, what) in [
            (r#"{"capacities":{"develop":{"light":-1}}}"#, "a negative"),
            (r#"{"capacities":{"develop":{"light":"1"}}}"#, "a string"),
        ] {
            assert!(
                serde_json::from_str::<CapacitiesFrame>(text).is_err(),
                "{what} capacity is refused"
            );
        }
    }

    #[test]
    fn the_link_url_follows_the_servers_scheme() {
        assert_eq!(
            link_url("https://app.afkd.sh").unwrap(),
            "wss://app.afkd.sh/api/machine/link"
        );
        assert_eq!(
            link_url("http://127.0.0.1:4321/").unwrap(),
            "ws://127.0.0.1:4321/api/machine/link"
        );
        let err = link_url("ftp://app.afkd.sh").unwrap_err();
        assert_eq!(
            err.to_string(),
            "the server ftp://app.afkd.sh is not an http:// or https:// address"
        );
    }

    #[test]
    fn a_plain_http_server_is_warned_of_and_no_other() {
        assert_eq!(
            plain_http_warning("http://127.0.0.1:8080").as_deref(),
            Some(
                "afkd: AFKD_CLOUD_URL is http://127.0.0.1:8080: the credential and the config \
                 travel unencrypted"
            )
        );
        assert_eq!(
            plain_http_warning("http://ビルド.example:8080/").as_deref(),
            Some(
                "afkd: AFKD_CLOUD_URL is http://ビルド.example:8080/: the credential and the \
                 config travel unencrypted"
            )
        );
        assert_eq!(plain_http_warning("https://app.afkd.sh"), None);
        assert_eq!(plain_http_warning("ftp://127.0.0.1:21"), None);
    }

    #[test]
    fn debug_leaves_the_credential_out() {
        let shown = format!("{:?}", membership());
        assert!(!shown.contains("afk_machine_"), "{shown}");
        assert!(
            shown.contains("orbit-日本") && shown.ends_with(".. }"),
            "{shown}"
        );
    }
}
