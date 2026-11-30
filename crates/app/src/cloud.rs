//! The daemon's side of a machine joined to an organization: the [`Machine`] keeps the
//! [`link`] to the server open and runs the configurations the server assigns it, side by side
//! and held in memory only. Each assignment is the whole truth, and each configuration in it is
//! decided alone, by [`plan`], against the files it was last applied with and what runs: a save
//! in one reads that one again and leaves the others running unread, and one the machine was
//! taken out of lets its runs finish and goes while the others run on. A configuration that
//! imports a plugin the machine lacks installs it first, while the config before it keeps
//! running. Why a configuration's config does not run goes back over the link among the
//! machine's [`problems`], for its rows, and so does what each instance it runs is doing and each
//! run's trace, through its [`feed`]. The server may ask it to start, stop or restart a
//! configuration's service: it does so to the copies it runs of that service alone, as `afkd
//! start`, `afkd stop` and `afkd restart` do on the control socket, and answers whether it did.
//! The server may also ask it to set how many runs one of a configuration's queues admits at
//! once: it sets its lane of that configuration's queue alone, as `afkd queue` does, and answers
//! with the capacity the lane holds now. It tells the server the capacity each queue of each
//! configuration it runs admits, whenever one changes, by the server's ask, `afkd queue`, a
//! service's `afkd.set_capacity` or a reload that puts the declared one back. It tells the server
//! the version of each plugin each of its configurations imports, and the server may ask it to
//! update one: it does so as `afkd update` does, refused when the new version adds a load error to
//! a configuration importing it, then reads each of those configurations again and restarts their
//! live services, each run finishing first, and answers with the version it holds now. A start the
//! server asks of a copy `pool.2` of an `n(N)` pool builds that copy here, whether or not the
//! machine holds the pool's `.0`, and a stop of one removes it once its run has finished: the
//! server grows and shrinks such a pool over its machines, below the N its lines tell it, and the
//! machine never does. A machine whose link has been down for 8 minutes places each configuration
//! as though it were not among its live machines, so its `n(N)` services stop before the server
//! hands them on at 10, each run finishing first, and a run still in flight is killed at 9; one
//! alone in its configuration keeps every copy, and the first frame after the link returns places
//! them again. An organization not paid for runs nothing: its machine drains, then removes the
//! plugins it installed for the configurations.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_engine::clock::Clock;
use afkd_engine::control::{LifecycleOutcome, QUIT_REFUSAL};
use afkd_lang::{fold_name, instance_base, instance_split, unqualified, MAX_QUEUE_CAPACITY};
use afkd_wire::cloud::{
    Answer, AnswerFrame, Assignment, CloudInstall, CloudStatus, Configuration, LinkState,
    Membership, PluginUpdateCall, ProblemKind, QueueCapacityCall, Said, ServiceCall, ServiceVerb,
};
use afkd_wire::status::now_ms;

use crate::configurations::ConfigurationFault;

use self::feed::Feed;
use self::link::{Link, LinkEvent};
use self::problems::ConfigurationProblem;
use self::transport::Connect;

pub(crate) mod feed;
pub(crate) mod link;
pub(crate) mod problems;
pub(crate) mod transport;

/// Where a reload reads its config.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigSource<'a> {
    /// The machine's own files, the entry file at the path.
    Files(&'a Path),
    /// The configurations sent by the server and held in memory, each loaded apart.
    Cloud {
        /// The server they came from.
        server: &'a str,
        /// Each configuration read again, by its name: its files, its live machines and the
        /// copies its other machines run.
        configurations: &'a BTreeMap<String, Configuration>,
        /// The configurations that run on as they do, their files not read again: each keeps
        /// the config it runs, if it has one.
        unchanged: &'a BTreeSet<String>,
        /// Of those read, the ones that do not run whatever their files say, and why, one line
        /// per plugin they import that is not installed: each keeps its last good config, if it
        /// has one.
        refused: &'a BTreeMap<String, Vec<String>>,
        /// The copies of an `n(N)` pool the server asked this machine for in each
        /// configuration, by the configuration's name and then the copy's declared name
        /// (`pool.2`): each is built beside the services the machine runs of it.
        asked: &'a BTreeMap<String, BTreeSet<String>>,
        /// This machine's name in its organization, which the services of `on` match their
        /// patterns against.
        machine: &'a str,
    },
    /// No config: a joined machine in no configuration, which runs nothing.
    Nothing(&'a Membership),
}

/// What an applied reload changed, for a machine to arm and stop what no operator will.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The new config's services.
    pub services: Vec<String>,
    /// The new config's services that arm at start.
    pub autostart: Vec<String>,
    /// Each `n(N)` pool of the configurations the machine runs, by its base `.0` named under its
    /// configuration, with its N: read from each configuration's whole config, so a machine that
    /// does not hold the `.0` still knows the pool's N.
    pub pools: BTreeMap<String, usize>,
    /// The services the reload added, each started by the reload when it `autostart`s.
    pub added: Vec<String>,
    /// The services the reload removed while they ran, left running.
    pub orphaned: Vec<String>,
    /// The running services whose config changed, each restarted by the reload on its new
    /// recipe once no run is in flight.
    pub stale: Vec<String>,
    /// Each configuration that does not run as it was sent, and why.
    pub faults: BTreeMap<String, ConfigurationFault>,
}

/// How one plugin a configuration imports fared when the machine installed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// It was placed, at the version its manifest declares.
    Placed(String),
    /// It was installed already when the install looked, by another hand.
    Present,
    /// It is not installed, and why.
    Failed(String),
}

/// One plugin a machine installed for a configuration, and how it fared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installed {
    /// The plugin, `@scope/leaf`, as the configuration imports it.
    pub plugin: String,
    /// How its install fared.
    pub outcome: InstallOutcome,
}

/// How the update of a plugin a configuration imports fared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Updated {
    /// It moved from one version to another.
    Moved {
        /// The version that was installed.
        from: String,
        /// The version installed now.
        to: String,
    },
    /// Its source declares the version installed, which it stays at.
    Current(String),
    /// It stays at the version it was, and why: its source could not be fetched, or its new
    /// version does not load a configuration importing it.
    Kept(String),
}

/// The daemon a [`Machine`] drives: its reload, its plugins, its running set and its control
/// channel.
pub(crate) trait Daemon {
    /// Reloads from `source`, as a local reload does: what it applied, or why nothing was, the
    /// last good config kept.
    fn reload(&mut self, source: ConfigSource<'_>) -> Result<Applied, String>;
    /// The plugins a configuration's `files` import that are not installed, sorted, each once.
    fn missing_plugins(&self, files: &BTreeMap<String, String>) -> Vec<String>;
    /// Each plugin a configuration's `files` import, with the version installed, as `afkd
    /// plugins` shows it, `None` for one not installed.
    fn plugin_versions(&self, files: &BTreeMap<String, String>)
        -> BTreeMap<String, Option<String>>;
    /// Updates the installed `plugin` off the caller's thread, as `afkd update <name>` does,
    /// refused when its new version adds a load error to any of `configurations`, each the name
    /// and files of one importing it, and hands how it fared to [`Machine::on_updated`] with
    /// `generation` and `ticket`.
    fn update(
        &self,
        generation: u64,
        ticket: u64,
        plugin: &str,
        configurations: Vec<(String, BTreeMap<String, String>)>,
    );
    /// Installs `plugins` off the caller's thread, as `afkd install <name>` does each, marking
    /// each one it places as installed for `organization`'s configurations, and hands what each
    /// did to [`Machine::on_installed`] with `generation` and `ticket`.
    fn install(&self, generation: u64, ticket: u64, organization: &str, plugins: Vec<String>);
    /// The installed plugins a daemon joined to `organization` installed for its configurations,
    /// whichever process placed them, as their marks on disk say, in listing order.
    fn placed(&self, organization: &str) -> Vec<String>;
    /// Removes `plugin`, one installed for the organization's configurations, as `afkd uninstall
    /// <name>` does: why not, when the removal is refused.
    fn uninstall(&self, plugin: &str) -> Result<(), String>;
    /// The services armed now, a pool's copies, grown or asked for, under their own names.
    fn live(&self) -> HashSet<String>;
    /// Arms `service`, returning once the supervisor has taken the start up or a bounded wait
    /// has passed, so a [`live`](Self::live) read after it counts the service if it armed.
    fn start(&self, service: &str);
    /// Stops `service` and its copies gracefully: each run finishes first.
    fn stop(&self, service: &str);
    /// Force-stops `service`, one stuck finishing a run after a [`stop`](Self::stop): kills the run
    /// in flight rather than wait for it.
    fn force(&self, service: &str);
    /// Stops `service` gracefully and arms it again on the config staged for it.
    fn restart(&self, service: &str);
    /// Forgets the stopped `service`, a drained configuration's, so nothing of it is left.
    fn forget(&self, service: &str);
    /// Does `verb` to each of `services` as `afkd <verb>` on the control socket does it, and hands
    /// `settled` how each one ended, in their order, once each has or [`ANSWER_WAIT`] has passed,
    /// off the caller's thread.
    fn control(&self, verb: ServiceVerb, services: Vec<String>, settled: Settled);
    /// The lanes the last applied reload declares, each configuration's under its name,
    /// `develop/heavy`.
    fn lanes(&self) -> Vec<String>;
    /// Each lane the last applied reload declares, by its name under its configuration,
    /// `develop/heavy`, with the capacity it admits now, which a set may have moved from the
    /// declared one.
    fn capacities(&self) -> BTreeMap<String, u32>;
    /// Sets `lane` to admit `capacity` runs at once, as `afkd queue` does on the control socket,
    /// telling every attached dashboard and the daemon log: the capacity it admits now, `None`
    /// with no such lane.
    fn set_capacity(&self, lane: &str, capacity: u32) -> Option<u32>;
    /// Writes one line about the link to stderr and the daemon log.
    fn note(&self, line: &str);
}

/// What a [`Daemon::control`] hands how each service it addressed ended, from a thread of its own.
pub(crate) type Settled = Box<dyn FnOnce(Vec<LifecycleOutcome>) + Send>;

/// How long the link stays down before the machine stops the copies the server hands on. The
/// server hands a machine's copies to another 10 minutes after its link closes, so
/// this leaves two minutes for each run to finish, and [`KILL_AFTER`] one of them for a run that
/// does not.
const CUT_AFTER: Duration = Duration::from_mins(8);

/// How long the link stays down before the machine kills a run still in flight in a copy it
/// stopped at [`CUT_AFTER`]: a minute before the server's 10 minutes, when it hands the copies on.
const KILL_AFTER: Duration = Duration::from_mins(9);

/// The clock a machine times its link by.
struct LinkClock(Arc<dyn Clock + Send + Sync>);

impl fmt::Debug for LinkClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkClock")
    }
}

/// What a link that stayed down for [`CUT_AFTER`] cost the machine: the copies its reload stopped,
/// and whether the ones still finishing a run were forced.
#[derive(Debug)]
struct Cut {
    /// The services the cut reload dropped from the machine's config, each stopped while it ran.
    copies: BTreeSet<String>,
    /// Whether the copies among them still stopping at [`KILL_AFTER`] were forced.
    forced: bool,
}

/// How long a machine waits for a call's services to settle before it answers how far they got.
/// The server waits 15 s for the answer (its `LINK_ANSWER`), which leaves room for the link's read
/// tick after this.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(10);

/// What a frame asks of each configuration, against what each was last applied with and what is
/// live.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Read again: each new to the machine, each whose files, live machines or copies run
    /// elsewhere changed, each one forced.
    pub reload: Vec<String>,
    /// Run on as they do, their files not read again.
    pub unchanged: Vec<String>,
    /// Left the frame while services of theirs are live: each with the live services to stop.
    pub drain: BTreeMap<String, Vec<String>>,
    /// Left the frame with nothing of theirs live: dropped at once.
    pub drop: Vec<String>,
}

/// Decides what `frame` asks of each configuration, given what each configuration was last
/// `applied` with, the ones still `draining`, the applied `services` and the services `live`
/// now. Each configuration is decided alone: one sent as it was, its files, live machines and
/// copies run elsewhere the same, runs on unread unless `force` names it, so a save in one, or a
/// machine of one coming or going, reads that one only. A
/// configuration of the frame that is still draining is in none of the lists: it waits for its
/// drain.
pub(crate) fn plan(
    applied: &BTreeMap<String, Configuration>,
    draining: &BTreeMap<String, Vec<String>>,
    services: &[String],
    live: &HashSet<String>,
    frame: &Assignment,
    force: impl Fn(&str) -> bool,
) -> Plan {
    let mut plan = Plan::default();
    for (name, configuration) in &frame.configurations {
        if draining.contains_key(name) {
            continue;
        }
        if !force(name) && applied.get(name) == Some(configuration) {
            plan.unchanged.push(name.clone());
        } else {
            plan.reload.push(name.clone());
        }
    }
    for name in applied.keys() {
        if frame.configurations.contains_key(name) {
            continue;
        }
        let stop: Vec<String> = services
            .iter()
            .filter(|service| of_configuration(service, name))
            .filter(|service| live.iter().any(|live| of_family(live, service)))
            .cloned()
            .collect();
        if stop.is_empty() {
            plan.drop.push(name.clone());
        } else {
            plan.drain.insert(name.clone(), stop);
        }
    }
    plan
}

/// Whether `name`, a service, queue or other definition of the config a joined daemon runs, is
/// one of configuration `configuration`'s, named `<configuration>/…`.
pub(crate) fn of_configuration(name: &str, configuration: &str) -> bool {
    name.strip_prefix(configuration)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The lane of `lanes`, a joined daemon's lanes each named under its configuration, that is
/// `configuration`'s queue `queue` as the configuration declares it, matched as names fold:
/// `None` when the configuration declares no such queue here.
fn lane_of(configuration: &str, queue: &str, lanes: &[String]) -> Option<String> {
    let wanted = fold_name(queue);
    lanes
        .iter()
        .find(|lane| {
            of_configuration(lane, configuration) && fold_name(unqualified(lane)) == wanted
        })
        .cloned()
}

/// Whether the live `name` is `service` or one of its pool's copies, `service.2`: grown by the
/// machine's own pool, or asked for by the server in an `n(N)` one.
fn of_family(name: &str, service: &str) -> bool {
    name.strip_prefix(service)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The N of the pool `service`, a base `.0` or a copy of it, belongs to, among `pools`, each
/// pool's base with its N: the pool whose family is `service`'s, matched as names fold. `None`
/// for a service of no pool of them.
fn pool_size(pools: &BTreeMap<String, usize>, service: &str) -> Option<usize> {
    let family = fold_name(instance_base(service)?);
    pools
        .iter()
        .find(|(base, _)| instance_base(base).is_some_and(|of| fold_name(of) == family))
        .map(|(_, n)| *n)
}

/// The install in flight, one at a time: its ticket, and the configurations that wait for it.
/// `waiting` is `None` once none waits: they left the frame, or no longer import what it
/// installs, and the install only records what it did.
#[derive(Debug)]
struct Install {
    ticket: u64,
    waiting: Option<Waiting>,
}

/// The update in flight, one at a time: its ticket, the id of the server's call it answers, and
/// the plugin it updates.
#[derive(Debug)]
struct Update {
    ticket: u64,
    id: String,
    plugin: String,
}

/// The configurations that wait for an install, by name, as each imports a plugin it installs,
/// and those plugins.
#[derive(Debug, PartialEq, Eq)]
struct Waiting {
    importing: Vec<String>,
    plugins: Vec<String>,
}

/// Why one configuration's config does not run as it was sent: the line that says so, naming
/// it, and what the machine reports of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fault {
    /// The line `status.json`'s `fault` holds of it.
    line: String,
    /// What it reports to the server.
    problem: ConfigurationProblem,
}

impl Fault {
    /// The fault of configuration `name`, of `kind`, for `why`, the line's reason, and `lines`,
    /// each reason the machine reports: a save whose last good config is `kept` running says it
    /// runs the one before.
    fn new(name: &str, kind: ProblemKind, why: &str, lines: Vec<String>, kept: bool) -> Self {
        Self {
            line: fault_of(name, why, kept),
            problem: ConfigurationProblem { kind, lines, kept },
        }
    }

    /// The fault of configuration `name` refused for the plugins it imports, each line of
    /// `lines` one plugin's.
    fn of_plugins(name: &str, lines: &[String], kept: bool) -> Self {
        Self::new(
            name,
            ProblemKind::Plugin,
            &lines.join("; "),
            lines.to_vec(),
            kept,
        )
    }
}

/// What the plugins a frame's configurations import leave of them to read.
struct Refusals {
    /// The configurations that load now, or whose kept config is placed anew: each one that is
    /// not waiting for an install, and each one that is and was moved.
    reading: Vec<String>,
    /// Of those, the ones that do not run whatever their files say, one line per plugin each.
    refused: BTreeMap<String, Vec<String>>,
    /// Of those, the ones waiting for an install, whose fault stands as it was.
    installing: BTreeSet<String>,
}

/// Whether `sent` places a configuration otherwise than `applied` did: its machine, its live
/// machines or the copies run elsewhere differ. Its files are not compared.
fn moved(applied: &Configuration, sent: &Configuration) -> bool {
    applied.machine != sent.machine
        || applied.machines != sent.machines
        || applied.elsewhere != sent.elsewhere
}

/// A joined daemon's cloud side: its membership, the link and where it stands, how long it has
/// been down and what a link down that long cost, the feed of what it tells the server besides
/// its report, the last assignment the server sent, what each configuration was applied with and
/// the ones whose config runs, the configurations draining and the services leaving, the pool
/// copies the server asked it for and the ones it runs, the plugins it tried to install and the
/// install in flight, the plugin update in flight, why each configuration it was last sent that
/// does not run does not, whether the organization is paid for, and the plugins installed for the
/// configurations it could not remove.
#[derive(Debug)]
pub(crate) struct Machine {
    membership: Membership,
    generation: u64,
    link: Option<Link>,
    feed: Arc<Feed>,
    state: LinkState,
    /// Why the link waits, while it does.
    reason: Option<String>,
    /// When the link came to `state` (epoch ms).
    since_ms: u64,
    /// The clock the link's downtime is read from.
    clock: LinkClock,
    /// When the link first was lost since it last connected, while it is down.
    down_since: Option<Instant>,
    /// What the link down for [`CUT_AFTER`] did, until the first frame after it returns.
    cut: Option<Cut>,
    /// The last frame the server sent, as sent: while a cut is in force the machine plans,
    /// refuses and applies a view of it.
    held: Option<Assignment>,
    /// Each configuration as it was last applied, its files, live machines and copies run
    /// elsewhere, by its name, whether its config runs or not: one sent the same again is not
    /// read again.
    applied: BTreeMap<String, Configuration>,
    /// Of those, the ones whose config runs, as sent or their last good one.
    running: Vec<String>,
    applied_services: Vec<String>,
    /// Each configuration that left the frame while services of its were live, and those
    /// services: it is forgotten once none of them is.
    draining: BTreeMap<String, Vec<String>>,
    /// The services a reload removed while they ran, stopped: each goes once nothing of it is
    /// live, or starts again if a later reload put it back meanwhile.
    leaving: BTreeSet<String>,
    /// The copies of an `n(N)` pool the server asked this machine to start, by their
    /// configuration, then their declared names (`pool.2`): each is built on every reload of
    /// the configuration until the server asks to stop it. Memory alone, so a restart forgets
    /// them and the server asks again.
    asked: BTreeMap<String, BTreeSet<String>>,
    /// The pool copies the machine runs or that are still finishing a run, by their names here,
    /// each with its pool's N: the `.0` of each `n(N)` pool it holds and each copy it was asked
    /// for. Their lines are marked with that N.
    pooled: BTreeMap<String, usize>,
    /// Whether the next take reloads though no configuration's files changed: a reapply asks
    /// for one, and after a refused reload what runs may still hold a configuration that left.
    reload_due: bool,
    /// Each plugin installed for this assignment, and why it is not installed when it is not:
    /// tried once, until the next save, move or reapply.
    attempted: BTreeMap<String, Option<String>>,
    install: Option<Install>,
    update: Option<Update>,
    /// The configurations read again because a plugin they import moved, while the take that
    /// reads them runs: each of their live services restarts.
    renewed: BTreeSet<String>,
    /// The last install or update ticket handed out.
    tickets: u64,
    /// Each configuration whose config does not run as sent, and why.
    faults: BTreeMap<String, Fault>,
    /// Whether the last frame said the organization is not paid for.
    unpaid: bool,
    /// Whether the last frame said the machine is in no pool.
    unpooled: bool,
    /// The plugins installed for the configurations whose removal was refused since the
    /// organization last turned unpaid: not tried again until it is paid for and turns unpaid
    /// anew.
    kept: BTreeSet<String>,
}

impl Machine {
    /// A machine of `membership` whose link, of `generation`, opens through `connect`, sends what
    /// `feed` holds and tells `events` what it hears. It runs nothing until the server sends its
    /// configurations. With no `connect`, its TLS could not be set up, and it waits with nothing
    /// to wait for.
    pub(crate) fn start(
        membership: Membership,
        generation: u64,
        connect: Option<Arc<dyn Connect>>,
        clock: Arc<dyn Clock + Send + Sync>,
        feed: Arc<Feed>,
        events: impl Fn(u64, LinkEvent) + Send + 'static,
    ) -> Self {
        feed.start(&membership.machine);
        let link = connect.map(|connect| {
            Link::start(
                &membership,
                generation,
                connect,
                Arc::clone(&clock),
                Arc::clone(&feed),
                events,
            )
        });
        let (state, reason) = match link {
            Some(_) => (LinkState::Connecting, None),
            None => (
                LinkState::Waiting,
                Some("the link's TLS could not be set up".to_owned()),
            ),
        };
        Self {
            membership,
            generation,
            link,
            feed,
            state,
            reason,
            since_ms: now_ms(),
            clock: LinkClock(clock),
            down_since: None,
            cut: None,
            held: None,
            applied: BTreeMap::new(),
            running: Vec::new(),
            applied_services: Vec::new(),
            draining: BTreeMap::new(),
            leaving: BTreeSet::new(),
            asked: BTreeMap::new(),
            pooled: BTreeMap::new(),
            reload_due: false,
            attempted: BTreeMap::new(),
            install: None,
            update: None,
            renewed: BTreeSet::new(),
            tickets: 0,
            faults: BTreeMap::new(),
            unpaid: false,
            unpooled: false,
            kept: BTreeSet::new(),
        }
    }

    /// The membership the machine links with.
    pub(crate) fn membership(&self) -> &Membership {
        &self.membership
    }

    /// What `status.json`'s `cloud` block says of the machine: its link, the configurations it
    /// runs and how many live machines each has, whether it was sent any, why the configurations
    /// it was sent do not run, what it installs for them, whether the organization is paid for
    /// and whether the machine is in no pool. The configurations an install waits for are named
    /// in one line, joined by `, `.
    pub(crate) fn status(&self) -> CloudStatus {
        CloudStatus {
            server: self.membership.server.clone(),
            link: self.state,
            configurations: self.running.clone(),
            live_machines: self
                .running
                .iter()
                .filter_map(|name| {
                    let held = self.held.as_ref()?.configurations.get(name)?;
                    Some((name.clone(), held.machines.len()))
                })
                .collect(),
            assigned: self.held.is_some(),
            reason: self.reason.clone(),
            since_ms: self.since_ms,
            fault: self.fault_line(),
            installing: self
                .install
                .as_ref()
                .and_then(|install| install.waiting.as_ref())
                .map(|waiting| CloudInstall {
                    configuration: waiting.importing.join(", "),
                    plugins: waiting.plugins.clone(),
                }),
            unpaid: self.unpaid,
            unpooled: self.unpooled,
            // The runs' output stays out of the status file; the server is sent it.
            problems: self
                .feed
                .problems()
                .list()
                .into_iter()
                .map(|problem| afkd_wire::cloud::Problem {
                    log: None,
                    ..problem
                })
                .collect(),
        }
    }

    /// Why the configurations the server last sent do not run, each one's line naming it,
    /// joined by `; `; `None` when they all run or are still being installed for.
    pub(crate) fn fault_line(&self) -> Option<String> {
        (!self.faults.is_empty()).then(|| {
            self.faults
                .values()
                .map(|fault| fault.line.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        })
    }

    /// Whether a configuration drains or a removed service still stops, so the daemon looks
    /// again soon.
    pub(crate) fn is_pending(&self) -> bool {
        !self.draining.is_empty() || !self.leaving.is_empty()
    }

    /// Whether the link is down with a frame held and its copies not yet forced, so the daemon
    /// looks again soon whether [`CUT_AFTER`] or [`KILL_AFTER`] has come.
    pub(crate) fn awaits_cut(&self) -> bool {
        self.down_since.is_some()
            && self.held.is_some()
            && !self.cut.as_ref().is_some_and(|cut| cut.forced)
    }

    /// Cuts the machine's copies as the link's downtime asks, so none runs beside the machine the
    /// server hands it to. Down for [`CUT_AFTER`], and nothing cut yet, it takes the held frame
    /// again as a view that places each configuration without this machine among its live
    /// machines, which stops its `n(N)` services and the `.0` of its pools, each run finishing
    /// first. Down for [`KILL_AFTER`], it tries that again if the reload was
    /// refused, then forces each copy it cut that still finishes a run. A configuration of which
    /// the frame names this machine the only live one is not read again, so it keeps every copy.
    pub(crate) fn watch_link(&mut self, daemon: &mut dyn Daemon) {
        let Some(since) = self.down_since else {
            return;
        };
        if self.held.is_none() {
            return;
        }
        let down = self.clock.0.now().saturating_duration_since(since);
        if down >= CUT_AFTER && self.cut.is_none() {
            daemon.note(&format!(
                "cloud: no link to {} for {} minutes; stopping the copies the server hands on",
                self.membership.server,
                CUT_AFTER.as_secs() / 60,
            ));
            self.cut = Some(Cut {
                copies: BTreeSet::new(),
                forced: false,
            });
            self.take_cut(daemon);
        }
        if down < KILL_AFTER || self.cut.as_ref().is_none_or(|cut| cut.forced) {
            return;
        }
        if self.reload_due {
            self.take_cut(daemon);
        }
        let copies: Vec<String> = self
            .cut
            .iter()
            .flat_map(|cut| &cut.copies)
            .filter(|copy| self.leaving.contains(*copy))
            .cloned()
            .collect();
        if !copies.is_empty() {
            daemon.note(&format!(
                "cloud: no link to {} for {} minutes; killing the runs of {} still in flight",
                self.membership.server,
                KILL_AFTER.as_secs() / 60,
                copies.join(", ")
            ));
        }
        for copy in &copies {
            daemon.force(copy);
        }
        if let Some(cut) = &mut self.cut {
            cut.forced = true;
        }
    }

    /// Takes the held frame again under the cut, and records the services the reload dropped from
    /// the config as the copies the cut stopped.
    fn take_cut(&mut self, daemon: &mut dyn Daemon) {
        let before = self.applied_services.clone();
        if let Some(held) = self.held.clone() {
            self.take(held, &|_| false, daemon);
        }
        let dropped: Vec<String> = before
            .into_iter()
            .filter(|service| !self.applied_services.contains(service))
            .collect();
        if let Some(cut) = &mut self.cut {
            cut.copies.extend(dropped);
        }
    }

    /// Takes what the link of `generation` heard. An event of a link already replaced is
    /// dropped: it may still arrive from a thread left to finish an open.
    pub(crate) fn on_event(&mut self, generation: u64, event: LinkEvent, daemon: &mut dyn Daemon) {
        if generation != self.generation {
            return;
        }
        let server = &self.membership.server;
        match event {
            LinkEvent::Connected => {
                daemon.note(&format!("cloud: linked to {server}"));
                self.down_since = None;
                self.link_to(LinkState::Connected, None);
            }
            LinkEvent::Lost(why) => {
                daemon.note(&format!("cloud: no link to {server} ({why}); trying again"));
                self.down_since.get_or_insert(self.clock.0.now());
                self.link_to(LinkState::Waiting, Some(why));
            }
            LinkEvent::Refused => {
                daemon.note(&format!(
                    "cloud: {server} refused this machine's credential; it runs nothing"
                ));
                self.link_to(LinkState::Refused, None);
                // A refused credential says nothing of whether the organization is paid for or
                // whether the machine is in a pool.
                let frame = Assignment {
                    unpaid: self.unpaid,
                    unpooled: self.unpooled,
                    ..no_configuration()
                };
                self.take(frame, &|_| false, daemon);
            }
            LinkEvent::Assignment(frame) => {
                // The link is back: this frame is planned against the view the cut applied, and
                // places the copies again.
                self.cut = None;
                self.take(frame, &|_| false, daemon);
            }
            LinkEvent::Service(call) => self.obey(call, daemon),
            LinkEvent::QueueCapacity(call) => self.obey_capacity(call, daemon),
            LinkEvent::PluginUpdate(call) => self.obey_update(call, daemon),
            LinkEvent::Skipped(what) => {
                daemon.note(&format!(
                    "cloud: {server} sent a frame this daemon passes over ({what})"
                ));
            }
        }
    }

    /// Applies the last assignment again, as a local reload re-reads its files: every
    /// configuration's files are read again, and each plugin that could not be installed is
    /// tried again.
    pub(crate) fn reapply(&mut self, daemon: &mut dyn Daemon) {
        self.attempted.clear();
        // A machine in no configuration reloads too, though there is nothing to read: one that
        // just joined runs none of its own files from now on.
        if self.applied.is_empty() {
            self.reload_due = true;
        }
        let frame = self.held.clone().unwrap_or_else(no_configuration);
        self.take(frame, &|_| true, daemon);
    }

    /// Does what the server's `call` asks to the copies this machine runs of the service it names,
    /// in the configuration it names, and to nothing else, as `afkd <verb>` does each on the
    /// control socket, and answers over the link once they settled: done and what was done, or
    /// refused and why. A configuration the machine does not run, as a paused or unpaid machine
    /// runs none, and a name of which no copy is placed on this machine, are refused before
    /// anything is sent.
    ///
    /// The one name with no copy yet that a start still works on is a copy `<base>.<k>`, of
    /// index 1 or more, of an `n(N)` pool: the machine records the ask, reads the
    /// configuration again so the copy is built from the pool's base, and arms it as it arms
    /// any copy. A stop of such a copy forgets the ask and reads the configuration again, so the
    /// copy leaves once its run has finished.
    fn obey(&mut self, call: ServiceCall, daemon: &mut dyn Daemon) {
        let ServiceCall {
            id,
            configuration,
            name,
            verb,
        } = call;
        daemon.note(&format!(
            "cloud: {} asks to {} {configuration}'s {name}",
            self.membership.server,
            verb.control().word()
        ));
        let feed = Arc::clone(&self.feed);
        let refuse = |why: String| {
            feed.answer(&AnswerFrame {
                answer: Answer {
                    id: id.clone(),
                    said: Said::Refused(why),
                    capacity: None,
                    from: None,
                    version: None,
                },
            });
        };
        if let Some(why) = self.unrun(&configuration) {
            refuse(why);
            return;
        }
        let mut live = daemon.live();
        let mut targets = self.copies(&configuration, &name, &live);
        let new_copy = instance_split(&name).is_some_and(|(_, index)| index >= 1);
        if targets.is_empty() && new_copy && matches!(verb, ServiceVerb::Start) {
            self.asked
                .entry(configuration.clone())
                .or_default()
                .insert(name.clone());
            self.reread(&configuration, daemon);
            live = daemon.live();
            targets = self.copies(&configuration, &name, &live);
            if targets.is_empty() {
                self.forget_asked(&configuration, std::slice::from_ref(&name));
            }
        }
        if targets.is_empty() {
            refuse(format!(
                "this machine runs no copy of {configuration}'s {name}"
            ));
            return;
        }
        let addressed = targets.clone();
        let stopped = targets.clone();
        daemon.control(
            verb,
            targets,
            Box::new(move |outcomes| {
                let said = said(verb, &addressed, &live, &outcomes);
                feed.answer(&AnswerFrame {
                    answer: Answer {
                        id,
                        said,
                        capacity: None,
                        from: None,
                        version: None,
                    },
                });
            }),
        );
        // The stop is sent: the copies it asked to stop no longer stand asked for, so reading the
        // configuration again orphans each one still running, which leaves once its run ends.
        if matches!(verb, ServiceVerb::Stop) && self.forget_asked(&configuration, &stopped) {
            self.reread(&configuration, daemon);
        }
    }

    /// Reads `configuration` again from the assignment held, its asks as they stand now.
    fn reread(&mut self, configuration: &str, daemon: &mut dyn Daemon) {
        if let Some(held) = self.held.clone() {
            self.take(held, &|name| name == configuration, daemon);
        }
    }

    /// Forgets the copies of `configuration` among `names` the server asked for, each a name here
    /// or a name under the configuration, matched as names fold: whether any was asked for.
    fn forget_asked(&mut self, configuration: &str, names: &[String]) -> bool {
        let Some(asked) = self.asked.get_mut(configuration) else {
            return false;
        };
        let gone: BTreeSet<String> = names
            .iter()
            .map(|name| fold_name(unqualified(name)))
            .collect();
        let before = asked.len();
        asked.retain(|ask| !gone.contains(&fold_name(ask)));
        let forgot = asked.len() < before;
        if asked.is_empty() {
            self.asked.remove(configuration);
        }
        forgot
    }

    /// Sets this machine's lane of the queue the server's `call` names, in the configuration it
    /// names and in no other, to admit the runs it asks at once, as `afkd queue` does on the
    /// control socket, and answers over the link at once: done with the capacity the lane holds
    /// now, or refused and why.
    fn obey_capacity(&self, call: QueueCapacityCall, daemon: &dyn Daemon) {
        let QueueCapacityCall {
            id,
            configuration,
            queue,
            capacity,
        } = call;
        daemon.note(&format!(
            "cloud: {} asks to set {configuration}'s queue {queue} to capacity {capacity}",
            self.membership.server
        ));
        let (said, capacity) = match self.set_lane(&configuration, &queue, capacity, daemon) {
            Ok(now) => {
                self.report_capacities(daemon);
                (Said::Done(format!("capacity {now}")), Some(now))
            }
            Err(why) => (Said::Refused(why), None),
        };
        self.feed.answer(&AnswerFrame {
            answer: Answer {
                id,
                said,
                capacity,
                from: None,
                version: None,
            },
        });
    }

    /// Updates the plugin the server's `call` names, one the configuration it names imports, as
    /// `afkd update <name>` does, off the main loop, and answers once it ended, by
    /// [`on_updated`](Self::on_updated). A configuration the machine is not in, a plugin the
    /// configuration does not import or that is not installed here, and an update while another is
    /// under way are refused, checked in that order, and answered at once.
    fn obey_update(&mut self, call: PluginUpdateCall, daemon: &dyn Daemon) {
        let PluginUpdateCall {
            id,
            configuration,
            plugin,
        } = call;
        daemon.note(&format!(
            "cloud: {} asks to update {configuration}'s plugin {plugin}",
            self.membership.server
        ));
        if let Err(why) = self.updatable(&configuration, &plugin, daemon) {
            self.feed.answer(&AnswerFrame {
                answer: Answer {
                    id,
                    said: Said::Refused(why),
                    capacity: None,
                    from: None,
                    version: None,
                },
            });
            return;
        }
        self.tickets += 1;
        let importing = self.importing(&plugin, daemon);
        daemon.update(self.generation, self.tickets, &plugin, importing);
        self.update = Some(Update {
            ticket: self.tickets,
            id,
            plugin,
        });
    }

    /// Why this machine does not update `configuration`'s `plugin`, as it answers the server;
    /// `Ok` when it may. Only a configuration of the last assignment is its to update, whether its
    /// config runs or not, since an update may be what makes it run: one taken out, draining or
    /// of an organization not paid for is not.
    fn updatable(
        &self,
        configuration: &str,
        plugin: &str,
        daemon: &dyn Daemon,
    ) -> Result<(), String> {
        let files = self
            .held
            .as_ref()
            .and_then(|held| held.configurations.get(configuration))
            .map(|sent| &sent.files)
            .ok_or_else(|| format!("this machine is not in {configuration}"))?;
        match daemon.plugin_versions(files).get(plugin) {
            None => return Err(format!("{configuration} imports no plugin {plugin}")),
            Some(None) => return Err(format!("{plugin} is not installed on this machine")),
            Some(Some(_)) => {}
        }
        match &self.update {
            Some(update) => Err(format!(
                "an update of {} is under way on this machine; ask again once it is done",
                update.plugin
            )),
            None => Ok(()),
        }
    }

    /// Each configuration of the last assignment whose files import `plugin`: its name and its
    /// files.
    fn importing(
        &self,
        plugin: &str,
        daemon: &dyn Daemon,
    ) -> Vec<(String, BTreeMap<String, String>)> {
        self.held
            .iter()
            .flat_map(|held| &held.configurations)
            .filter(|(_, sent)| daemon.plugin_versions(&sent.files).contains_key(plugin))
            .map(|(name, sent)| (name.clone(), sent.files.clone()))
            .collect()
    }

    /// Takes what the update of `generation` and `ticket` did: answers the server and says so,
    /// and once the plugin moved, reads again each configuration of the last assignment that
    /// imports it and restarts each of their live services, its run finishing first. The reload
    /// sees no plugin's version, so the link restarts them, where a save's changed services are
    /// restarted by the reload itself. An update of a link already replaced, or not the one in
    /// flight, is dropped.
    pub(crate) fn on_updated(
        &mut self,
        generation: u64,
        ticket: u64,
        outcome: Updated,
        daemon: &mut dyn Daemon,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(Update { id, plugin, .. }) = self.update.take_if(|update| update.ticket == ticket)
        else {
            return;
        };
        let moved = matches!(outcome, Updated::Moved { .. });
        let (said, line, from, version) = match outcome {
            Updated::Moved { from, to } => (
                Said::Done(format!("{from} → {to}")),
                format!("cloud: updated {plugin} {from} → {to}"),
                Some(from),
                Some(to),
            ),
            Updated::Current(version) => (
                Said::Done(format!("already current at {version}")),
                format!("cloud: {plugin} is already current at {version}"),
                None,
                Some(version),
            ),
            Updated::Kept(why) => (
                Said::Refused(why.clone()),
                format!("cloud: {plugin} could not be updated: {why}"),
                None,
                None,
            ),
        };
        daemon.note(&line);
        self.feed.answer(&AnswerFrame {
            answer: Answer {
                id,
                said,
                capacity: None,
                from,
                version,
            },
        });
        if let (true, Some(held)) = (moved, self.held.clone()) {
            self.renewed = self
                .importing(&plugin, daemon)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            let renewed = self.renewed.clone();
            self.take(held, &|name| renewed.contains(name), daemon);
            self.renewed.clear();
        }
        if self.unpaid && !self.is_pending() {
            self.drop_placed(daemon);
        }
        self.report_plugins(daemon);
        self.report_capacities(daemon);
    }

    /// Tells the feed the version of each plugin each configuration of the last assignment
    /// imports, as `afkd plugins` shows it.
    fn report_plugins(&self, daemon: &dyn Daemon) {
        let plugins = self
            .held
            .iter()
            .flat_map(|held| &held.configurations)
            .map(|(name, sent)| (name.clone(), daemon.plugin_versions(&sent.files)))
            .collect();
        self.feed.plugins(plugins);
    }

    /// Tells the feed the capacity each queue of each configuration the machine runs admits now,
    /// each by the name its configuration declares it by, `jobs.heavy`; a configuration with no
    /// queue holds none. The feed queues the frame only when it differs from the last.
    pub(crate) fn report_capacities(&self, daemon: &dyn Daemon) {
        let lanes = daemon.capacities();
        let capacities = self
            .running
            .iter()
            .map(|configuration| {
                let queues = lanes
                    .iter()
                    .filter(|(lane, _)| of_configuration(lane, configuration))
                    .map(|(lane, capacity)| (unqualified(lane).to_owned(), *capacity))
                    .collect();
                (configuration.clone(), queues)
            })
            .collect();
        self.feed.capacities(capacities);
    }

    /// Sets this machine's lane of `configuration`'s `queue` to admit `capacity` runs at once:
    /// the capacity it admits now, or why it was not set. A configuration the machine does not
    /// run, as a paused or unpaid machine runs none, a queue it does not declare, and a capacity
    /// past [`MAX_QUEUE_CAPACITY`] are refused, checked in that order, before anything is set.
    fn set_lane(
        &self,
        configuration: &str,
        queue: &str,
        capacity: u32,
        daemon: &dyn Daemon,
    ) -> Result<u32, String> {
        if let Some(why) = self.unrun(configuration) {
            return Err(why);
        }
        let no_queue = || format!("{configuration} has no queue {queue} on this machine");
        let lane = lane_of(configuration, queue, &daemon.lanes()).ok_or_else(no_queue)?;
        // Refuse a capacity past the bound, which the socket would clamp, as `afkd queue` refuses
        // one before it dials: the server asked for a number the lane cannot hold.
        if capacity as usize > MAX_QUEUE_CAPACITY {
            return Err(format!(
                "capacity must be 0 to {MAX_QUEUE_CAPACITY}, not {capacity}"
            ));
        }
        daemon.set_capacity(&lane, capacity).ok_or_else(no_queue)
    }

    /// Why this machine does not run `configuration`, as it answers the server: the
    /// configuration's fault line, or that it does not run it; `None` while it runs it.
    fn unrun(&self, configuration: &str) -> Option<String> {
        if self.running.iter().any(|name| name == configuration) {
            return None;
        }
        Some(self.faults.get(configuration).map_or_else(
            || format!("this machine does not run {configuration}"),
            |fault| fault.line.clone(),
        ))
    }

    /// The copies of `configuration`'s service `name` this machine runs, by their names here and
    /// sorted: each one the last reload loaded or `live` holds, so the minted copies of the
    /// machine's own pool too, and the copies of an `n(N)` pool the server asked for, whose
    /// name under the configuration folds to `name` or is a copy of it, and none a reload removed
    /// that is still stopping.
    fn copies(&self, configuration: &str, name: &str, live: &HashSet<String>) -> Vec<String> {
        let wanted = fold_name(name);
        self.applied_services
            .iter()
            .chain(live)
            .filter(|service| {
                of_configuration(service, configuration) && !self.leaving.contains(*service)
            })
            .filter(|service| {
                let declared = unqualified(service);
                fold_name(declared) == wanted
                    || instance_base(declared).is_some_and(|base| fold_name(base) == wanted)
            })
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Takes what the install of `generation` and `ticket` did: records how each plugin fared,
    /// then reads again each configuration that waited for it, or, once the organization is not
    /// paid for and nothing drains or stops, removes the plugins installed for the
    /// configurations. An install of a link already replaced, or not the one in flight, is
    /// dropped.
    pub(crate) fn on_installed(
        &mut self,
        generation: u64,
        ticket: u64,
        results: Vec<Installed>,
        daemon: &mut dyn Daemon,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(install) = self.install.take_if(|install| install.ticket == ticket) else {
            return;
        };
        for Installed { plugin, outcome } in results {
            let problem = match outcome {
                InstallOutcome::Placed(version) => {
                    daemon.note(&format!("cloud: installed {plugin} {version}"));
                    None
                }
                InstallOutcome::Present => {
                    daemon.note(&format!("cloud: {plugin} is installed already"));
                    None
                }
                InstallOutcome::Failed(problem) => {
                    daemon.note(&format!(
                        "cloud: {plugin} could not be installed: {problem}"
                    ));
                    Some(problem)
                }
            };
            self.attempted.insert(plugin, problem);
        }
        if let Some(waiting) = install.waiting {
            if let Some(held) = self.held.clone() {
                self.take(
                    held,
                    &|name| waiting.importing.iter().any(|w| w == name),
                    daemon,
                );
            }
        }
        if self.unpaid && !self.is_pending() {
            self.drop_placed(daemon);
        }
        self.report_plugins(daemon);
        self.report_capacities(daemon);
    }

    /// Forgets each removed service once nothing of it is live, or starts it again if the config
    /// holds it once more. Forgets the services of each draining configuration once none of them
    /// is live, then takes the last assignment again, so a configuration put back during its
    /// drain loads. Of an organization not paid for, once nothing drains or stops, it removes
    /// the plugins installed for the configurations.
    pub(crate) fn settle(&mut self, daemon: &mut dyn Daemon) {
        if !self.leaving.is_empty() {
            self.settle_leaving(daemon);
        }
        if self.draining.is_empty() {
            return;
        }
        let live = daemon.live();
        let settled: Vec<String> = self
            .draining
            .iter()
            .filter(|(_, services)| {
                services
                    .iter()
                    .all(|service| !live.iter().any(|name| of_family(name, service)))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if settled.is_empty() {
            return;
        }
        for name in &settled {
            for service in self.draining.remove(name).unwrap_or_default() {
                daemon.forget(&service);
            }
        }
        let frame = self.held.clone().unwrap_or_else(no_configuration);
        self.take(frame, &|_| false, daemon);
    }

    /// Forgets each leaving service nothing of which is live any more, or starts it again when
    /// the config applied since builds it: it was armed when it left, so it is armed when it
    /// comes back.
    fn settle_leaving(&mut self, daemon: &dyn Daemon) {
        let live = daemon.live();
        let settled: Vec<String> = self
            .leaving
            .iter()
            .filter(|service| !live.iter().any(|name| of_family(name, service)))
            .cloned()
            .collect();
        for service in settled {
            self.leaving.remove(&service);
            if self.applied_services.contains(&service) {
                daemon.start(&service);
            } else {
                daemon.forget(&service);
            }
        }
        // A pool copy that finished leaving is no pool copy of the machine's any more.
        self.pooled.retain(|service, _| {
            self.applied_services.contains(service) || self.leaving.contains(service)
        });
        self.place();
        if self.unpaid && !self.is_pending() {
            self.drop_placed(daemon);
        }
    }

    /// Leaves the organization: stops the link and the feed, and stops the configurations' live
    /// services, each run finishing first.
    pub(crate) fn leave(self, daemon: &dyn Daemon) {
        if let Some(link) = self.link {
            link.stop();
        }
        self.feed.stop();
        let live = daemon.live();
        for service in &self.applied_services {
            if live.iter().any(|name| of_family(name, service)) {
                daemon.stop(service);
            }
        }
    }

    /// Takes `frame` as the server's word, deciding each configuration alone: one new to the
    /// machine, or whose files, live machines or copies run elsewhere changed, or that `force`
    /// names, is read again; one that left
    /// stops its live services, each run finishing first, and goes once they settled; every
    /// other one runs on unread. One that imports a plugin not installed waits for its install,
    /// running what it ran. A frame of an organization not paid for is one of no configuration,
    /// and once nothing of the configurations runs, the plugins installed for them go. A frame
    /// of a machine in no pool is one of no configuration too, but leaves the plugins be.
    fn take(
        &mut self,
        mut frame: Assignment,
        force: &dyn Fn(&str) -> bool,
        daemon: &mut dyn Daemon,
    ) {
        // An organization not paid for, or a machine in no pool, runs nothing, whatever the
        // frame's configurations hold.
        if frame.unpaid || frame.unpooled {
            frame.configurations.clear();
        }
        // A copy the server asked for lives with its configuration: one that left the frame, as
        // every one does of an organization not paid for, forgets what was asked of it.
        self.asked
            .retain(|name, _| frame.configurations.contains_key(name));
        self.paid_to(frame.unpaid, daemon);
        self.pooled_to(frame.unpooled, daemon);
        // A save or a move tries each plugin again; the same files, as a reconnect resends them
        // or as a machine coming or going sends them with its copies placed anew, do not.
        let changed = self.held.as_ref().is_none_or(|held| {
            !held
                .configurations
                .iter()
                .map(|(name, configuration)| (name, &configuration.files))
                .eq(frame
                    .configurations
                    .iter()
                    .map(|(name, configuration)| (name, &configuration.files)))
        });
        if changed {
            self.attempted.clear();
        }
        // A fault is the word on one configuration, moot once the server no longer sends it.
        if self
            .faults
            .keys()
            .any(|name| !frame.configurations.contains_key(name))
        {
            let mut faults = std::mem::take(&mut self.faults);
            faults.retain(|name, _| frame.configurations.contains_key(name));
            self.fault_to(faults);
        }
        // An install the configurations that left waited for is not waited for: the others
        // waiting are decided again below.
        if let Some(install) = &mut self.install {
            if let Some(waiting) = &install.waiting {
                let gone: Vec<&str> = waiting
                    .importing
                    .iter()
                    .filter(|name| !frame.configurations.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                if let [name] = gone.as_slice() {
                    daemon.note(&format!(
                        "cloud: {name} is no longer this machine's configuration; its plugin \
                         install is not waited for"
                    ));
                } else if !gone.is_empty() {
                    daemon.note(&format!(
                        "cloud: {} are no longer this machine's configurations; their plugin \
                         install is not waited for",
                        gone.join(", ")
                    ));
                }
                if !gone.is_empty() {
                    install.waiting = None;
                }
            }
        }
        // A configuration waiting for an install is read with each frame, so it waits on, or
        // loads once it no longer imports what the install places.
        let waits: Vec<String> = self
            .install
            .as_ref()
            .and_then(|install| install.waiting.as_ref())
            .map_or_default(|waiting| waiting.importing.clone());
        // The frame is held as sent; a cut plans, refuses and applies a view of it.
        self.held = Some(frame.clone());
        let frame = self.cut_view(frame);
        let plan = plan(
            &self.applied,
            &self.draining,
            &self.applied_services,
            &daemon.live(),
            &frame,
            |name| force(name) || waits.iter().any(|waiting| waiting == name),
        );
        // A configuration that left stops its live services and is forgotten once they settled;
        // the others do not wait for it, since its services are named under it alone.
        let left = !plan.drain.is_empty() || !plan.drop.is_empty();
        for (name, services) in plan.drain {
            for service in &services {
                daemon.stop(service);
            }
            self.applied.remove(&name);
            self.draining.insert(name, services);
        }
        for name in &plan.drop {
            self.applied.remove(name);
        }
        let Refusals {
            reading,
            refused,
            installing,
        } = self.plugin_refusals(&frame, &plan.reload, daemon);
        // A configuration refused for a plugin keeps a config that is placed by each frame, so
        // one whose placement moved is read again, though no config of its own is loaded.
        let placed_anew = reading
            .iter()
            .filter(|name| refused.contains_key(*name))
            .any(|name| {
                self.applied
                    .get(name)
                    .zip(frame.configurations.get(name))
                    .is_some_and(|(applied, sent)| moved(applied, sent))
            });
        if left
            || self.reload_due
            || placed_anew
            || reading.iter().any(|name| !refused.contains_key(name))
        {
            self.apply(&frame, &reading, &refused, &installing, daemon);
        } else if !reading.is_empty() {
            // Each configuration read is refused for a plugin: nothing reloads, each keeps what
            // it runs, and the same files sent again are not read again. One waiting for an
            // install keeps the word it had.
            let faults = refused
                .iter()
                .filter(|(name, _)| !installing.contains(*name))
                .map(|(name, lines)| {
                    let fault = Fault::of_plugins(name, lines, self.running.contains(name));
                    (name.clone(), fault)
                })
                .collect();
            for name in &reading {
                if let Some(configuration) = frame.configurations.get(name) {
                    self.applied.insert(name.clone(), configuration.clone());
                }
            }
            let read: Vec<String> = reading
                .into_iter()
                .filter(|name| !installing.contains(name))
                .collect();
            self.fail(&read, faults, daemon);
        }
        // The plugins installed for the configurations go once nothing of them runs; a drain or a
        // stop removes them as it settles, so none goes from under a run in flight.
        if self.unpaid && !self.is_pending() {
            self.drop_placed(daemon);
        }
        self.report_plugins(daemon);
        self.report_capacities(daemon);
    }

    /// `frame` as this machine plans it: as sent, unless the link's cut is in force, when each
    /// configuration whose live machines are not this machine alone is placed as though this
    /// machine were not one of them, so it wins none of its `n(N)` services. A configuration
    /// that names this machine its only live machine is left as sent, since no other machine takes
    /// its copies over.
    fn cut_view(&self, mut frame: Assignment) -> Assignment {
        if self.cut.is_some() {
            for configuration in frame.configurations.values_mut() {
                let alone = configuration.machines.len() == 1
                    && configuration.machines.contains(&configuration.machine);
                if !alone {
                    configuration.machines.remove(&configuration.machine);
                }
            }
        }
        frame
    }

    /// Records whether the organization is paid for, as `unpaid` says, and says so when that
    /// changes. A change tries each plugin kept from removal again once the organization next
    /// turns unpaid.
    fn paid_to(&mut self, unpaid: bool, daemon: &dyn Daemon) {
        if self.unpaid == unpaid {
            return;
        }
        self.unpaid = unpaid;
        self.kept.clear();
        let organization = &self.membership.organization;
        daemon.note(&if unpaid {
            format!("cloud: {organization} is not paid for; this machine runs nothing until it is")
        } else {
            format!("cloud: {organization} is paid for again")
        });
    }

    /// Records whether the machine is in no pool, as `unpooled` says, and says so when it turns
    /// so, naming where a machine is added to one. It says nothing when the machine is added to
    /// a pool: the configurations that pool holds run through the take.
    fn pooled_to(&mut self, unpooled: bool, daemon: &dyn Daemon) {
        if self.unpooled == unpooled {
            return;
        }
        self.unpooled = unpooled;
        if unpooled {
            let Membership {
                server,
                organization,
                machine,
                ..
            } = &self.membership;
            daemon.note(&format!(
                "cloud: {machine} is in no pool of {organization}; it runs nothing until it is added to one on {server}"
            ));
        }
    }

    /// Removes each plugin installed for the organization's configurations, whichever daemon
    /// process placed it, as `afkd uninstall` does, and says so. One whose removal is refused, as
    /// one the machine's own files import is, stays, said why, and is not tried again while the
    /// organization stays unpaid.
    fn drop_placed(&mut self, daemon: &dyn Daemon) {
        let organization = &self.membership.organization;
        for plugin in daemon.placed(organization) {
            if self.kept.contains(&plugin) {
                continue;
            }
            daemon.note(&match daemon.uninstall(&plugin) {
                Ok(()) => {
                    format!(
                        "cloud: removed {plugin}, installed for {organization}'s configurations"
                    )
                }
                Err(why) => {
                    let line = format!("cloud: {plugin} could not be removed: {why}");
                    // A note is no error the daemon log's own records name, so it is told here.
                    self.feed.problems().daemon_error(&line);
                    self.kept.insert(plugin);
                    line
                }
            });
        }
    }

    /// Moves the link to `state` for `reason`, stamping the time only when the state changes,
    /// so a link that keeps failing reads as waiting since its first failure.
    fn link_to(&mut self, state: LinkState, reason: Option<String>) {
        if self.state != state {
            self.state = state;
            self.since_ms = now_ms();
        }
        self.reason = reason;
    }

    /// Reloads `frame`'s configurations `reading`, each in `refused` keeping what it runs, beside
    /// the ones applied before, which run on unread. The reload itself starts each service it
    /// adds that `autostart`s and restarts each running service whose config changed on its new
    /// recipe once its run in flight ends. Then this does what no operator will: arms every
    /// service that `autostart`s of a configuration new to the machine, restarts the live
    /// services of one read again for a plugin that moved, and stops the services the save
    /// removed, each to go once it settled. Nothing of a configuration not read is armed,
    /// restarted or stopped, unless the merge no longer builds it: it is dropped, its services
    /// stopped. One the reload refuses keeps what it runs and says why, and the others run as
    /// sent. A configuration of `reading` that is `installing` is refused for a plugin being
    /// installed, and keeps the word on it that stood.
    fn apply(
        &mut self,
        frame: &Assignment,
        reading: &[String],
        refused: &BTreeMap<String, Vec<String>>,
        installing: &BTreeSet<String>,
        daemon: &mut dyn Daemon,
    ) {
        let configurations: BTreeMap<String, Configuration> = reading
            .iter()
            .filter_map(|name| Some((name.clone(), frame.configurations.get(name)?.clone())))
            .collect();
        let unchanged: BTreeSet<String> = self
            .applied
            .keys()
            .filter(|name| !configurations.contains_key(*name))
            .cloned()
            .collect();
        let source = if configurations.is_empty() && unchanged.is_empty() {
            ConfigSource::Nothing(&self.membership)
        } else {
            ConfigSource::Cloud {
                server: &self.membership.server,
                configurations: &configurations,
                unchanged: &unchanged,
                refused,
                asked: &self.asked,
                machine: &self.membership.machine,
            }
        };
        // The word on a configuration waiting for an install is not this reload's to change.
        let read: Vec<String> = reading
            .iter()
            .filter(|name| !installing.contains(*name))
            .cloned()
            .collect();
        let applied = match daemon.reload(source) {
            Ok(applied) => applied,
            Err(why) => {
                // Nothing of the frame applied: each configuration read keeps what it runs, and
                // is read again with the next frame.
                self.reload_due = true;
                let faults = read
                    .iter()
                    .map(|name| {
                        let kept = self.running.contains(name);
                        let lines = vec![why.clone()];
                        let fault = Fault::new(name, ProblemKind::Config, &why, lines, kept);
                        (name.clone(), fault)
                    })
                    .collect();
                self.fail(&read, faults, daemon);
                return;
            }
        };
        self.reload_due = false;
        let edited: Vec<String> = reading
            .iter()
            .filter(|name| self.applied.contains_key(*name))
            .cloned()
            .collect();
        let under = |names: &[String], service: &str| {
            names.iter().any(|name| of_configuration(service, name))
        };
        // An unchanged configuration the merged config no longer builds beside the others is
        // dropped with its fault, and read again with the next frame.
        let ran = std::mem::take(&mut self.running);
        self.running = configurations
            .keys()
            .chain(&unchanged)
            .filter(|name| match applied.faults.get(*name) {
                Some(fault) => fault.kept,
                None => !unchanged.contains(*name) || ran.contains(name),
            })
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let dropped: Vec<String> = unchanged
            .iter()
            .filter(|name| applied.faults.contains_key(*name))
            .cloned()
            .collect();
        for name in &dropped {
            self.applied.remove(name);
        }
        self.applied.extend(configurations);
        // A configuration refused for a plugin keeps that word; the reload's own is its config's.
        let faults = applied
            .faults
            .into_iter()
            .filter(|(name, _)| !installing.contains(name))
            .map(|(name, fault)| {
                let fault = match refused.get(&name) {
                    Some(lines) => Fault::of_plugins(&name, lines, fault.kept),
                    None => Fault::new(
                        &name,
                        ProblemKind::Config,
                        &fault.why,
                        fault.lines,
                        fault.kept,
                    ),
                };
                (name, fault)
            })
            .collect();
        self.fail(&read, faults, daemon);
        // The reload starts each service it adds that `autostart`s. A configuration new to the
        // machine is started here too, for one a rejoined link finds already in the config of
        // record, its services stopped by `leave` and not added by the reload; a `start` of one
        // the reload armed does nothing.
        for service in &applied.autostart {
            let fresh = reading
                .iter()
                .filter(|name| !edited.contains(name))
                .any(|name| of_configuration(service, name));
            if fresh {
                daemon.start(service);
            }
        }
        // A configuration read again because a plugin it imports moved restarts each live
        // service, its run finishing first: the reload sees no plugin's version, so none of them
        // went stale for it. A stale one the reload restarts itself, once its run ends, and a
        // restart sent beside it would cut that run short. A service the reload added is
        // already on the recipe it built, armed by the reload, and is not restarted.
        let armed = daemon.live();
        let renewed = applied.services.iter().filter(|service| {
            self.renewed
                .iter()
                .any(|name| of_configuration(service, name))
                && !applied.added.contains(*service)
                && armed.iter().any(|live| of_family(live, service))
                && !(under(&edited, service) && applied.stale.contains(*service))
        });
        for service in renewed {
            daemon.restart(service);
        }
        // A dropped configuration's services are orphans too: each is stopped, its run
        // finishing first, so none of them runs on unseen, and goes once it settled.
        for service in applied
            .orphaned
            .iter()
            .filter(|s| under(&edited, s) || under(&dropped, s))
        {
            daemon.stop(service);
            self.leaving.insert(service.clone());
        }
        // One that stopped and is built again before it settled is the reload's own, and is not
        // forgotten under it. A service the reload added afresh is the reload's own whether or
        // not its start has armed; one it kept is still leaving only while it is live.
        let live = daemon.live();
        self.leaving.retain(|service| {
            !applied.services.contains(service)
                || (!applied.added.contains(service)
                    && live.iter().any(|name| of_family(name, service)))
        });
        // A copy the server asked for that a configuration read again did not build, since it has
        // no such pool any more, stands asked for no longer.
        let built = |configuration: &str, ask: &str| {
            applied.services.iter().any(|service| {
                of_configuration(service, configuration)
                    && fold_name(unqualified(service)) == fold_name(ask)
            })
        };
        for (configuration, asks) in &mut self.asked {
            if reading.contains(configuration) {
                asks.retain(|ask| built(configuration, ask));
            }
        }
        self.asked.retain(|_, asks| !asks.is_empty());
        // The pool copies the machine runs, each with its pool's N: each pool's base it holds,
        // each copy built for an ask, and each of those that left while it ran, until its run
        // ends. The N is the pool's wherever the machine holds its base, so it is looked up by
        // family among every pool the configurations declare.
        let asked_copy = |service: &String| {
            self.asked.iter().any(|(configuration, asks)| {
                of_configuration(service, configuration)
                    && asks
                        .iter()
                        .any(|ask| fold_name(unqualified(service)) == fold_name(ask))
            })
        };
        self.pooled = applied
            .services
            .iter()
            .filter(|service| applied.pools.contains_key(*service) || asked_copy(service))
            .filter_map(|service| Some((service.clone(), pool_size(&applied.pools, service)?)))
            .chain(
                self.pooled
                    .iter()
                    .filter(|(service, _)| self.leaving.contains(*service))
                    .map(|(service, n)| (service.clone(), *n)),
            )
            .collect();
        self.applied_services = applied.services;
        self.place();
    }

    /// Tells the feed what the machine runs: its configurations, the services the last reload
    /// loaded with those still finishing a run after it, and which of them are pool copies.
    fn place(&self) {
        self.feed.place(
            &self.running,
            self.applied_services.iter().chain(&self.leaving),
            &self.pooled,
        );
    }

    /// Of the configurations `names` of `frame`, the ones that load now, and of those the ones
    /// that import a plugin that is not installed, once each plugin missing was tried, each with
    /// the line that says why. One importing a plugin not tried yet waits for its install, and
    /// keeps what it runs meanwhile: the plugins not tried go in one install, or wait for the
    /// install in flight, said whenever what waits changes. One waiting whose applied placement
    /// differs from the frame's is read as refused for the plugins being installed all the same,
    /// so its kept config is placed as the frame says, while its install goes on.
    fn plugin_refusals(
        &mut self,
        frame: &Assignment,
        names: &[String],
        daemon: &dyn Daemon,
    ) -> Refusals {
        let missing: BTreeMap<&String, Vec<String>> = names
            .iter()
            .filter_map(|name| Some((name, frame.configurations.get(name)?)))
            .map(|(name, configuration)| (name, daemon.missing_plugins(&configuration.files)))
            .filter(|(_, plugins)| !plugins.is_empty())
            .collect();
        let untried = |plugin: &&String| !self.attempted.contains_key(*plugin);
        let importing: Vec<String> = missing
            .iter()
            .filter(|(_, plugins)| plugins.iter().any(|plugin| untried(&plugin)))
            .map(|(name, _)| (*name).clone())
            .collect();
        let plugins: Vec<String> = missing
            .values()
            .flatten()
            .filter(untried)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let installing: BTreeSet<String> = importing
            .iter()
            .filter(|name| {
                self.applied
                    .get(*name)
                    .zip(frame.configurations.get(*name))
                    .is_some_and(|(applied, sent)| moved(applied, sent))
            })
            .cloned()
            .collect();
        let waiting = (!importing.is_empty()).then(|| Waiting {
            importing: importing.clone(),
            plugins: plugins.clone(),
        });
        // One install at a time: two of one plugin would race for its place. These wait for the
        // install in flight, and start their own once that ends.
        let says = match &self.install {
            Some(install) => install.waiting != waiting,
            None => waiting.is_some(),
        };
        if let (true, Some(waiting)) = (says, &waiting) {
            let imports = match waiting.importing.as_slice() {
                [_] => "imports",
                _ => "import",
            };
            let (which, them) = match waiting.plugins.as_slice() {
                [_] => ("which is", "it"),
                _ => ("which are", "them"),
            };
            daemon.note(&format!(
                "cloud: {} {imports} {}, {which} not installed; installing {them}",
                waiting.importing.join(", "),
                waiting.plugins.join(", ")
            ));
        }
        if let Some(install) = &mut self.install {
            install.waiting = waiting;
        } else if waiting.is_some() {
            self.tickets += 1;
            daemon.install(
                self.generation,
                self.tickets,
                &self.membership.organization,
                plugins,
            );
            self.install = Some(Install {
                ticket: self.tickets,
                waiting,
            });
        }
        let refused = missing
            .into_iter()
            .filter(|(name, _)| installing.contains(*name) || !importing.contains(name))
            .map(|(name, plugins)| {
                let why: Vec<String> = plugins
                    .iter()
                    .map(|plugin| match self.attempted.get(plugin) {
                        _ if installing.contains(name) => {
                            format!("plugin `{plugin}` is being installed")
                        }
                        Some(Some(problem)) => {
                            format!("plugin `{plugin}` could not be installed: {problem}")
                        }
                        _ => format!("plugin `{plugin}` is not installed"),
                    })
                    .collect();
                (name.clone(), why)
            })
            .collect();
        let reading = names
            .iter()
            .filter(|name| installing.contains(*name) || !importing.contains(name))
            .cloned()
            .collect();
        Refusals {
            reading,
            refused,
            installing,
        }
    }

    /// Records that the configurations in `faults` do not run, each for its fault, and says so;
    /// every other configuration `read` runs, and the word on each one not read stands.
    fn fail(&mut self, read: &[String], faults: BTreeMap<String, Fault>, daemon: &dyn Daemon) {
        for fault in faults.values() {
            daemon.note(&format!("cloud: {}", fault.line));
        }
        let mut standing = self.faults.clone();
        standing.retain(|name, _| !read.contains(name));
        standing.extend(faults);
        self.fault_to(standing);
    }

    /// Sets the configurations whose config does not run and why, and makes them the machine's
    /// configuration problems, which the link reports to the server for the machine's rows.
    fn fault_to(&mut self, faults: BTreeMap<String, Fault>) {
        self.faults = faults;
        self.feed.problems().set_configurations(
            self.faults
                .iter()
                .map(|(name, fault)| (name.clone(), fault.problem.clone())),
        );
    }
}

/// The line that says the configuration `name` does not run, for `why`: a save whose last good
/// config is `kept` running says it runs the one before.
fn fault_of(name: &str, why: &str, kept: bool) -> String {
    if kept {
        format!("{name}'s last save does not run, so it keeps running the one before: {why}")
    } else {
        format!("{name} does not run: {why}")
    }
}

/// What a machine answers for `verb` done to `targets`, the copies it addressed, from how each one
/// ended, `outcomes` in their order, read as `afkd <verb>` reads its outcome: a no-op is a copy so
/// already when `live`, the services armed before the call was sent, says it is, and the daemon
/// declining otherwise; a timeout is a command taken and still under way. The copies are named
/// under their configuration.
pub(crate) fn said(
    verb: ServiceVerb,
    targets: &[String],
    live: &HashSet<String>,
    outcomes: &[LifecycleOutcome],
) -> Said {
    if outcomes.iter().any(|outcome| {
        matches!(
            outcome,
            LifecycleOutcome::Refused
                | LifecycleOutcome::Interrupted
                | LifecycleOutcome::Undelivered
        )
    }) {
        return Said::Refused(QUIT_REFUSAL.to_owned());
    }
    if outcomes.contains(&LifecycleOutcome::Superseded) {
        return Said::Refused("another command overtook it before it settled".to_owned());
    }
    let so_already = |target: &String| match verb {
        ServiceVerb::Start => live.contains(target),
        ServiceVerb::Stop => !live.contains(target),
        ServiceVerb::Restart => false,
    };
    if targets
        .iter()
        .zip(outcomes)
        .any(|(target, outcome)| *outcome == LifecycleOutcome::NoOp && !so_already(target))
    {
        return Said::Refused(format!(
            "it is still stopping or was force-abandoned, so it did not {}",
            verb.control().word()
        ));
    }
    if outcomes.contains(&LifecycleOutcome::TimedOut) {
        let under_way = match verb {
            ServiceVerb::Start => "starting",
            ServiceVerb::Stop => "stopping: a run in flight finishes first",
            ServiceVerb::Restart => "restarting: a run in flight finishes first",
        };
        return Said::Done(under_way.to_owned());
    }
    let all_so = outcomes
        .iter()
        .all(|outcome| *outcome == LifecycleOutcome::NoOp);
    match verb {
        ServiceVerb::Start if all_so => return Said::Done("already running".to_owned()),
        ServiceVerb::Stop if all_so => return Said::Done("already stopped".to_owned()),
        _ => {}
    }
    let past = verb.control().past();
    if let [_] = targets {
        return Said::Done(past.to_owned());
    }
    let copies: Vec<&str> = targets.iter().map(|target| unqualified(target)).collect();
    Said::Done(format!("{past} ({})", copies.join(", ")))
}

/// The assignment of a machine in no configuration.
fn no_configuration() -> Assignment {
    Assignment {
        configurations: BTreeMap::new(),
        unpaid: false,
        unpooled: false,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::Mutex;

    use afkd_engine::clock::WaitOutcome;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::FakeClock;

    use super::transport::{OpenFault, Session};
    use super::*;

    /// The frame of `configurations`, each a `(name, daemon.afk)` this machine, `orbit`, is the
    /// one live machine of.
    fn frame(configurations: &[(&str, &str)]) -> Assignment {
        Assignment {
            configurations: configurations
                .iter()
                .map(|(name, daemon)| {
                    let files = BTreeMap::from([("daemon.afk".to_owned(), (*daemon).to_owned())]);
                    let configuration = Configuration {
                        files,
                        machine: "orbit".to_owned(),
                        machines: BTreeSet::from(["orbit".to_owned()]),
                        elsewhere: BTreeSet::new(),
                    };
                    ((*name).to_owned(), configuration)
                })
                .collect(),
            unpaid: false,
            unpooled: false,
        }
    }

    /// `frame` with configuration `name` sent to `machine`, among the live `machines`, the
    /// others running `elsewhere`.
    fn placing(
        mut frame: Assignment,
        name: &str,
        machine: &str,
        machines: &[&str],
        elsewhere: &[&str],
    ) -> Assignment {
        let configuration = frame
            .configurations
            .get_mut(name)
            .expect("the configuration");
        configuration.machine = machine.to_owned();
        configuration.machines = machines.iter().map(|&id| id.to_owned()).collect();
        configuration.elsewhere = elsewhere.iter().map(|&copy| copy.to_owned()).collect();
        frame
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn live(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn plan_decides_each_configuration_against_its_last_files_and_what_runs() {
        let applied =
            frame(&[("develop", "// 監視 one\n"), ("ops", "// 運用 one\n")]).configurations;
        let services = names(&["develop/ticker", "develop/builder", "ops/builder"]);
        let nothing = BTreeMap::new();
        let unforced = |_: &str| false;

        // The same files again: each runs on unread.
        let both = frame(&[("develop", "// 監視 one\n"), ("ops", "// 運用 one\n")]);
        assert_eq!(
            plan(&applied, &nothing, &services, &live(&[]), &both, unforced),
            Plan {
                unchanged: names(&["develop", "ops"]),
                ..Plan::default()
            }
        );

        // One whose files changed, and one new to the machine, are read; the other runs on.
        let saved = frame(&[
            ("develop", "// 監視 two\n"),
            ("nightly", "// 夜\n"),
            ("ops", "// 運用 one\n"),
        ]);
        assert_eq!(
            plan(
                &applied,
                &nothing,
                &services,
                &live(&["ops/builder"]),
                &saved,
                unforced
            ),
            Plan {
                reload: names(&["develop", "nightly"]),
                unchanged: names(&["ops"]),
                ..Plan::default()
            }
        );

        // Forced, the same files are read again.
        assert_eq!(
            plan(
                &applied,
                &nothing,
                &services,
                &live(&[]),
                &both,
                |name| name == "ops"
            ),
            Plan {
                reload: names(&["ops"]),
                unchanged: names(&["develop"]),
                ..Plan::default()
            }
        );

        // One that left while its service or a copy is live drains them alone; another
        // configuration's service of the same leaf, or a longer name, is not its.
        let develop = frame(&[("develop", "// 監視 one\n")]);
        assert_eq!(
            plan(
                &applied,
                &nothing,
                &services,
                &live(&["ops/builder.2", "ops/builderx", "develop/builder"]),
                &develop,
                unforced
            ),
            Plan {
                unchanged: names(&["develop"]),
                drain: BTreeMap::from([("ops".to_owned(), names(&["ops/builder"]))]),
                ..Plan::default()
            }
        );
        // With nothing of it live, it is dropped at once.
        assert_eq!(
            plan(
                &applied,
                &nothing,
                &services,
                &live(&["develop/ticker"]),
                &develop,
                unforced
            ),
            Plan {
                unchanged: names(&["develop"]),
                drop: names(&["ops"]),
                ..Plan::default()
            }
        );

        // One put back while it still drains is in no list: it waits for its drain.
        let draining = BTreeMap::from([("ops".to_owned(), names(&["ops/builder"]))]);
        let develop_only = frame(&[("develop", "// 監視 one\n")]).configurations;
        assert_eq!(
            plan(
                &develop_only,
                &draining,
                &services,
                &live(&[]),
                &both,
                |_| true
            ),
            Plan {
                reload: names(&["develop"]),
                ..Plan::default()
            }
        );

        // No configuration after no configuration asks nothing.
        assert_eq!(
            plan(
                &BTreeMap::new(),
                &nothing,
                &[],
                &live(&[]),
                &no_configuration(),
                unforced
            ),
            Plan::default()
        );
    }

    #[test]
    fn a_name_is_a_configurations_only_under_its_name() {
        assert!(of_configuration("develop/builder", "develop"));
        assert!(of_configuration("媒体-builds/ビルド", "媒体-builds"));
        assert!(!of_configuration("developer/builder", "develop"));
        assert!(!of_configuration("develop", "develop"));
        assert!(!of_configuration("ops/develop/builder", "develop"));
    }

    /// A [`Daemon`] that records what the machine asks of it.
    #[derive(Default)]
    struct Recorder {
        live: HashSet<String>,
        /// What the next reload applies, of the configurations it runs; `None` refuses it for
        /// `refusal`.
        applies: Option<Applied>,
        refusal: String,
        /// The plugins each `daemon.afk` text imports.
        imports: BTreeMap<String, Vec<String>>,
        /// The plugins installed.
        installed: HashSet<String>,
        /// The version of each plugin installed, `1.2.0` for one not named.
        versions: BTreeMap<String, String>,
        /// The plugins whose removal is refused, and why.
        pinned: BTreeMap<String, String>,
        /// The plugins installed for an organization's configurations, and its name.
        marked: Mutex<BTreeMap<String, String>>,
        /// The lanes the next reload declares, each under its configuration's name, with the
        /// capacity it declares.
        declared: BTreeMap<String, u32>,
        /// The lanes the last reload declared, with the capacity each admits now.
        lanes: Mutex<BTreeMap<String, u32>>,
        calls: Mutex<Vec<String>>,
        notes: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }

        fn notes(&self) -> Vec<String> {
            std::mem::take(&mut *self.notes.lock().unwrap())
        }

        /// Marks `plugin` as installed for `organization`'s configurations.
        fn mark(&self, plugin: &str, organization: &str) {
            self.marked
                .lock()
                .unwrap()
                .insert(plugin.to_owned(), organization.to_owned());
        }
    }

    /// `applied` with only what is of the configurations `runs`, as a reload that runs those
    /// alone reports it; its orphans are left whole.
    fn of_those(mut applied: Applied, runs: &[String]) -> Applied {
        let runs_it = |name: &String| runs.iter().any(|run| of_configuration(name, run));
        applied.services.retain(runs_it);
        applied.pools.retain(|name, _| runs_it(name));
        applied.autostart.retain(runs_it);
        applied.added.retain(runs_it);
        applied.stale.retain(runs_it);
        applied.faults.retain(|name, _| runs.contains(name));
        applied
    }

    impl Daemon for Recorder {
        fn reload(&mut self, source: ConfigSource<'_>) -> Result<Applied, String> {
            let (call, runs) = match source {
                ConfigSource::Files(path) => (format!("reload files {}", path.display()), vec![]),
                ConfigSource::Cloud {
                    configurations,
                    unchanged,
                    refused,
                    asked,
                    ..
                } => {
                    let runs: Vec<String> = configurations
                        .keys()
                        .chain(unchanged)
                        .cloned()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    // A machine among others, or beside copies run elsewhere, names them; one
                    // alone does not.
                    let placement = |configuration: &Configuration| {
                        let mut line = String::new();
                        let alone = configuration.elsewhere.is_empty()
                            && configuration.machines.len() == 1
                            && configuration.machines.contains(&configuration.machine);
                        if !alone {
                            let machines: Vec<&str> =
                                configuration.machines.iter().map(String::as_str).collect();
                            let _ = write!(
                                line,
                                " ({} of {}",
                                configuration.machine,
                                machines.join(", ")
                            );
                            if !configuration.elsewhere.is_empty() {
                                let elsewhere: Vec<&str> =
                                    configuration.elsewhere.iter().map(String::as_str).collect();
                                let _ = write!(line, "; elsewhere {}", elsewhere.join(", "));
                            }
                            line.push(')');
                        }
                        line
                    };
                    let call = runs
                        .iter()
                        .map(|name| match (configurations.get(name), refused.get(name)) {
                            (configuration, Some(why)) => {
                                let mut line =
                                    format!("refuse configuration {name}: {}", why.join("; "));
                                line.push_str(&configuration.map_or_default(placement));
                                line
                            }
                            (Some(configuration), None) => {
                                let mut line = format!(
                                    "reload configuration {name} {:?}",
                                    configuration.files.get("daemon.afk")
                                );
                                line.push_str(&placement(configuration));
                                // The pool copies the server asked for are named.
                                if let Some(asks) = asked.get(name).filter(|asks| !asks.is_empty())
                                {
                                    let asks: Vec<&str> = asks.iter().map(String::as_str).collect();
                                    let _ = write!(line, " asking {}", asks.join(", "));
                                }
                                line
                            }
                            (None, None) => format!("keep configuration {name}"),
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    (call, runs)
                }
                ConfigSource::Nothing(_) => ("reload nothing".to_owned(), vec![]),
            };
            self.calls.lock().unwrap().push(call);
            let applied = match source {
                ConfigSource::Nothing(_) => Ok(Applied::default()),
                _ => self
                    .applies
                    .clone()
                    .map(|applied| of_those(applied, &runs))
                    .ok_or_else(|| self.refusal.clone()),
            };
            // An applied reload declares its lanes at their declared capacity, whatever a set
            // moved them to.
            if applied.is_ok() {
                *self.lanes.lock().unwrap() = self
                    .declared
                    .iter()
                    .filter(|(lane, _)| runs.iter().any(|run| of_configuration(lane, run)))
                    .map(|(lane, capacity)| (lane.clone(), *capacity))
                    .collect();
            }
            applied
        }

        fn missing_plugins(&self, files: &BTreeMap<String, String>) -> Vec<String> {
            files
                .get("daemon.afk")
                .and_then(|text| self.imports.get(text))
                .into_iter()
                .flatten()
                .filter(|plugin| !self.installed.contains(*plugin))
                .cloned()
                .collect()
        }

        fn plugin_versions(
            &self,
            files: &BTreeMap<String, String>,
        ) -> BTreeMap<String, Option<String>> {
            files
                .get("daemon.afk")
                .and_then(|text| self.imports.get(text))
                .into_iter()
                .flatten()
                .map(|plugin| {
                    let version = self.installed.contains(plugin).then(|| {
                        self.versions
                            .get(plugin)
                            .cloned()
                            .unwrap_or_else(|| "1.2.0".to_owned())
                    });
                    (plugin.clone(), version)
                })
                .collect()
        }

        fn update(
            &self,
            generation: u64,
            ticket: u64,
            plugin: &str,
            configurations: Vec<(String, BTreeMap<String, String>)>,
        ) {
            let names: Vec<String> = configurations.into_iter().map(|(name, _)| name).collect();
            self.calls.lock().unwrap().push(format!(
                "update {generation}.{ticket} {plugin} for {}",
                names.join(" ")
            ));
        }

        fn install(&self, generation: u64, ticket: u64, _: &str, plugins: Vec<String>) {
            self.calls.lock().unwrap().push(format!(
                "install {generation}.{ticket} {}",
                plugins.join(" ")
            ));
        }

        fn placed(&self, organization: &str) -> Vec<String> {
            self.marked
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, of)| *of == organization)
                .map(|(plugin, _)| plugin.clone())
                .collect()
        }

        fn uninstall(&self, plugin: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("uninstall {plugin}"));
            if let Some(why) = self.pinned.get(plugin) {
                return Err(why.clone());
            }
            self.marked.lock().unwrap().remove(plugin);
            Ok(())
        }

        fn live(&self) -> HashSet<String> {
            self.live.clone()
        }

        fn start(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("start {service}"));
        }

        fn stop(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("stop {service}"));
        }

        fn force(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("force {service}"));
        }

        fn restart(&self, service: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("restart {service}"));
        }

        fn forget(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("forget {service}"));
        }

        /// Records the call and settles each service at once, done as asked.
        fn control(&self, verb: ServiceVerb, services: Vec<String>, settled: Settled) {
            self.calls.lock().unwrap().push(format!(
                "control {} {}",
                verb.control().word(),
                services.join(" ")
            ));
            settled(vec![LifecycleOutcome::Completed; services.len()]);
        }

        fn lanes(&self) -> Vec<String> {
            self.lanes.lock().unwrap().keys().cloned().collect()
        }

        fn capacities(&self) -> BTreeMap<String, u32> {
            self.lanes.lock().unwrap().clone()
        }

        /// Records the call and sets a lane it holds as asked.
        fn set_capacity(&self, lane: &str, capacity: u32) -> Option<u32> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("capacity {lane} {capacity}"));
            let mut lanes = self.lanes.lock().unwrap();
            let held = lanes.get_mut(lane)?;
            *held = capacity;
            Some(capacity)
        }

        fn note(&self, line: &str) {
            self.notes.lock().unwrap().push(line.to_owned());
        }
    }

    fn machine() -> Machine {
        machine_on(Arc::new(FakeClock::new([])))
    }

    /// A machine whose link is timed by `clock`.
    fn machine_on(clock: Arc<dyn Clock + Send + Sync>) -> Machine {
        Machine::start(
            Membership {
                server: "https://app.afkd.sh".to_owned(),
                organization: "acme".to_owned(),
                machine: "orbit-日本".to_owned(),
                credential: "afk_machine_test".to_owned(),
            },
            3,
            None,
            clock,
            Arc::new(Feed::new()),
            |_, _| {},
        )
    }

    /// A clock a test moves by hand: its `now` advances, which [`FakeClock`]'s never does.
    struct HandClock {
        start: Instant,
        elapsed: Mutex<Duration>,
    }

    impl HandClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                elapsed: Mutex::new(Duration::ZERO),
            })
        }

        /// Moves the clock to `minutes` past its start.
        fn at(&self, minutes: u64) {
            *self.elapsed.lock().unwrap() = Duration::from_mins(minutes);
        }
    }

    impl Clock for HandClock {
        fn now(&self) -> Instant {
            self.start + *self.elapsed.lock().unwrap()
        }

        fn wait(&self, _: Duration, _: &StopToken) -> WaitOutcome {
            WaitOutcome::Elapsed
        }
    }

    #[test]
    fn an_event_of_a_replaced_link_is_dropped_and_one_of_the_current_link_applied() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/ticker", "develop/manual"]),
                autostart: names(&["develop/ticker"]),
                added: names(&["develop/ticker", "develop/manual"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = frame(&[("develop", "// 監視\n")]);
        machine.on_event(2, LinkEvent::Assignment(develop.clone()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "generation 2 is gone");
        machine.on_event(3, LinkEvent::Assignment(develop), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"// 監視\\n\")",
                "start develop/ticker"
            ]
        );
    }

    /// An edit's added services and changed ones are the reload's to start and restart, so the
    /// link sends neither a `start` nor a `restart` for them: a `restart` beside the reload's
    /// own would cut the run it lets finish. It stops the removed ones, which no reload does.
    #[test]
    fn an_edit_leaves_its_adds_and_changes_to_the_reload_and_stops_the_removed_ones() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/ticker", "develop/builder"]),
                autostart: names(&["develop/ticker", "develop/builder"]),
                added: names(&["develop/ticker", "develop/builder"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["develop/ticker", "develop/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/ticker", "develop/nightly", "develop/parked"]),
            autostart: names(&["develop/ticker", "develop/nightly"]),
            added: names(&["develop/nightly", "develop/parked"]),
            orphaned: names(&["develop/builder"]),
            stale: names(&["develop/ticker"]),
            ..Applied::default()
        });
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "b")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"b\")",
                "stop develop/builder"
            ]
        );
        // A reload that applies nothing keeps the configuration, and the same frame again tries
        // it again; one that applies it is then no news.
        daemon.applies = None;
        for _ in 0..2 {
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "c")])),
                &mut daemon,
            );
        }
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"c\")",
                "reload configuration develop Some(\"c\")"
            ]
        );
        assert_eq!(machine.running, ["develop"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/ticker"]),
            autostart: names(&["develop/ticker"]),
            ..Applied::default()
        });
        for _ in 0..2 {
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "c")])),
                &mut daemon,
            );
        }
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"c\")"]);
    }

    /// A recorder whose reloads apply `builder` of `develop`, `nightly` and `ops` alike, each
    /// added and armed at start.
    fn building() -> Recorder {
        let builders = names(&["develop/builder", "nightly/builder", "ops/builder"]);
        Recorder {
            applies: Some(Applied {
                services: builders.clone(),
                autostart: builders.clone(),
                added: builders,
                ..Applied::default()
            }),
            ..Recorder::default()
        }
    }

    #[test]
    fn a_save_in_one_configuration_reloads_it_alone() {
        let mut daemon = building();
        let mut machine = machine();
        let sent = |develop: &str, ops: &str| {
            LinkEvent::Assignment(frame(&[("develop", develop), ("ops", ops)]))
        };
        machine.on_event(3, sent("// 監視 one\n", "// 運用\n"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"// 監視 one\\n\"); reload configuration ops \
                 Some(\"// 運用\\n\")",
                "start develop/builder",
                "start ops/builder"
            ]
        );
        daemon.live = live(&["develop/builder", "ops/builder"]);

        // Only `develop`'s files changed: `develop` alone is read, and its builder is the
        // reload's to restart; `ops` runs on unread, nothing of it started, restarted or stopped.
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "ops/builder"]),
            autostart: names(&["develop/builder", "ops/builder"]),
            stale: names(&["develop/builder"]),
            ..Applied::default()
        });
        machine.on_event(3, sent("// 監視 two\n", "// 運用\n"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"// 監視 two\\n\"); keep configuration ops"]
        );
        assert_eq!(machine.status().configurations, ["develop", "ops"]);

        // The same frame again, as a reconnect resends it, reads neither.
        machine.on_event(3, sent("// 監視 two\n", "// 運用\n"), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_configuration_that_leaves_drains_alone_and_the_others_run_on() {
        let mut daemon = building();
        let mut machine = machine();
        let both = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(both), &mut daemon);
        daemon.calls();
        daemon.live = live(&["develop/builder", "ops/builder"]);

        // Taken out of `ops` while its builder runs: that builder stops, its run finishing
        // first, and `develop` runs on unread.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "// 監視\n")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            ["stop ops/builder", "keep configuration develop"]
        );
        assert!(machine.is_pending());
        assert_eq!(machine.status().configurations, ["develop"]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "ops/builder still runs"
        );

        // Once its run finished, it is forgotten, and nothing of `develop` is touched.
        daemon.live = live(&["develop/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget ops/builder"]);
        assert!(!machine.is_pending());
        assert_eq!(machine.status().configurations, ["develop"]);
    }

    /// A machine, `orbit`, running `develop` alone beside `ops`: `develop` has two `builder`
    /// copies and `ops` one, all three live. `vega` then comes up in `develop` and wins
    /// `builder.1`, and the reload removes `develop/builder.1` here while it runs.
    fn vega_coming_up() -> (Machine, Recorder) {
        let copies = names(&["develop/builder.0", "develop/builder.1", "ops/builder"]);
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: copies.clone(),
                autostart: copies.clone(),
                added: copies,
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let both = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(both.clone()), &mut daemon);
        daemon.calls();
        daemon.live = live(&["develop/builder.0", "develop/builder.1", "ops/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/builder.0", "ops/builder"]),
            autostart: names(&["develop/builder.0", "ops/builder"]),
            orphaned: names(&["develop/builder.1"]),
            ..Applied::default()
        });
        machine.on_event(
            3,
            LinkEvent::Assignment(placing(both, "develop", "orbit", &["orbit", "vega"], &[])),
            &mut daemon,
        );
        // `develop` alone is read again, its files the same, and `ops` runs on unread. The copy
        // placed on `vega` stops, its run finishing first; the one that stays is not restarted.
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"// 監視\\n\") (orbit of orbit, vega); keep \
                 configuration ops",
                "stop develop/builder.1"
            ]
        );
        assert!(machine.is_pending());
        (machine, daemon)
    }

    #[test]
    fn a_copy_another_machine_coming_up_wins_finishes_its_run_then_goes_and_the_rest_run_on() {
        let (mut machine, mut daemon) = vega_coming_up();
        let status = machine.status();
        assert_eq!(status.configurations, ["develop", "ops"]);
        assert_eq!(
            status.live_machines,
            BTreeMap::from([("develop".to_owned(), 2), ("ops".to_owned(), 1)])
        );
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "develop/builder.1 still runs"
        );
        assert!(machine.is_pending());

        // Once its run finished, it is forgotten, and nothing else is touched.
        daemon.live = live(&["develop/builder.0", "ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder.1"]);
        assert!(!machine.is_pending());
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());

        // The same frame again, as a reconnect resends it, reads nothing.
        let placed = placing(
            frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]),
            "develop",
            "orbit",
            &["vega", "orbit"],
            &[],
        );
        machine.on_event(3, LinkEvent::Assignment(placed), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
    }

    /// The instances the lines frame a link would send as it opens now lists, each as
    /// `<configuration>/<instance>`.
    fn listed(machine: &Machine) -> Vec<String> {
        let opened = machine.feed.opened();
        let Some(text) = opened.first() else {
            return Vec::new();
        };
        let frame: serde_json::Value = serde_json::from_str(text).unwrap();
        let mut listed = Vec::new();
        for (configuration, instances) in frame["instances"].as_object().unwrap() {
            for instance in instances.as_object().unwrap().keys() {
                listed.push(format!("{configuration}/{instance}"));
            }
        }
        listed
    }

    #[test]
    fn the_feed_lists_what_a_reload_loaded_and_a_leaving_copy_until_it_settled_and_nothing_once_left(
    ) {
        let (mut machine, mut daemon) = vega_coming_up();
        assert_eq!(
            listed(&machine),
            ["develop/builder.0", "develop/builder.1", "ops/builder"],
            "builder.1 finishes its run on this machine"
        );
        daemon.live = live(&["develop/builder.0", "ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(listed(&machine), ["develop/builder.0", "ops/builder"]);
        let feed = Arc::clone(&machine.feed);
        machine.leave(&daemon);
        assert_eq!(
            feed.opened(),
            Vec::<String>::new(),
            "a machine that left tells nothing"
        );
    }

    #[test]
    fn a_copy_put_back_while_it_stops_starts_again_once_it_settled() {
        let (mut machine, mut daemon) = vega_coming_up();
        // `vega` is no longer live before `builder.1`'s run finished, so the copy is placed here
        // again: the reload adopts the copy still running, so nothing starts it yet.
        daemon.applies = Some(Applied {
            services: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            autostart: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            ..Applied::default()
        });
        let whole = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(whole), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"// 監視\\n\"); keep configuration ops"]
        );
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "develop/builder.1 still runs"
        );
        assert!(machine.is_pending());

        // Once it settled it is armed again, never forgotten.
        daemon.live = live(&["develop/builder.0", "ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["start develop/builder.1"]);
        assert!(!machine.is_pending());
    }

    #[test]
    fn a_copy_put_back_after_it_stopped_is_the_reloads_own() {
        let (mut machine, mut daemon) = vega_coming_up();
        // Its run finished before any settle, and `vega` is no longer live: the reload adds the
        // copy afresh and arms it itself, and no settle forgets it.
        daemon.live = live(&["develop/builder.0", "ops/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            autostart: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            added: names(&["develop/builder.1"]),
            ..Applied::default()
        });
        let whole = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(whole), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"// 監視\\n\"); keep configuration ops"]
        );
        assert!(!machine.is_pending());
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_copy_put_back_after_it_stopped_is_the_reloads_own_once_its_start_armed() {
        let (mut machine, mut daemon) = vega_coming_up();
        // As above, but the reload's start has armed the copy by the time the machine reads the
        // running set: the copy it added afresh is the reload's own, live or not.
        daemon.live = live(&["develop/builder.0", "develop/builder.1", "ops/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            autostart: names(&["develop/builder.0", "develop/builder.1", "ops/builder"]),
            added: names(&["develop/builder.1"]),
            ..Applied::default()
        });
        let whole = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(whole), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"// 監視\\n\"); keep configuration ops"]
        );
        assert!(!machine.is_pending(), "nothing of the copy is left leaving");

        // An operator stops it: it is not started again under them.
        daemon.live = live(&["develop/builder.0", "ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_refused_credential_drains_every_configuration() {
        let mut daemon = building();
        let mut machine = machine();
        let both = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(3, LinkEvent::Assignment(both), &mut daemon);
        daemon.calls();
        daemon.live = live(&["develop/builder", "ops/builder"]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["stop develop/builder", "stop ops/builder", "reload nothing"]
        );
        daemon.live = live(&["ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder"]);
        assert!(machine.is_pending(), "ops/builder still runs");
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget ops/builder"]);
        assert_eq!(machine.status().configurations, Vec::<String>::new());
    }

    #[test]
    fn an_unchanged_configuration_the_merge_refuses_is_read_again_next_frame() {
        let why = "plugin `@acme/kanban` is not installed — 運用";
        let mut daemon = building();
        let mut machine = machine();
        let sent = |develop: &str| {
            LinkEvent::Assignment(frame(&[("develop", develop), ("ops", "// 運用\n")]))
        };
        machine.on_event(3, sent("a"), &mut daemon);
        daemon.calls();
        daemon.live = live(&["develop/builder", "ops/builder"]);

        // A save in `develop`, and the merge no longer builds `ops` beside it: `ops` does not
        // run, says so, and its builder is stopped, its run finishing first.
        daemon.applies = Some(Applied {
            services: names(&["develop/builder"]),
            autostart: names(&["develop/builder"]),
            orphaned: names(&["ops/builder"]),
            faults: BTreeMap::from([(
                "ops".to_owned(),
                ConfigurationFault {
                    why: why.to_owned(),
                    lines: vec![why.to_owned()],
                    kept: false,
                },
            )]),
            ..Applied::default()
        });
        machine.on_event(3, sent("b"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"b\"); keep configuration ops",
                "stop ops/builder"
            ]
        );
        let line = format!("ops does not run: {why}");
        assert_eq!(machine.status().fault.as_deref(), Some(line.as_str()));
        assert_eq!(machine.status().configurations, ["develop"]);
        assert_eq!(daemon.notes(), [format!("cloud: {line}")]);

        // Its run finished. The next frame reads `ops` again, its files the same, and it runs
        // once it builds: it is new to the machine again, so it is started here, while
        // `develop`'s edit is the reload's own to arm.
        daemon.live = live(&["develop/builder"]);
        daemon.applies = building().applies;
        machine.on_event(3, sent("c"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"c\"); reload configuration ops \
                 Some(\"// 運用\\n\")",
                "start ops/builder"
            ]
        );
        assert_eq!(machine.status().fault, None);
        assert_eq!(machine.status().configurations, ["develop", "ops"]);
    }

    #[test]
    fn a_configuration_put_in_while_another_drains_runs_at_once() {
        let mut daemon = building();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();

        // Moved to `nightly` while `develop/builder` runs: it stops, and `nightly` runs at
        // once, its names its own.
        daemon.live = live(&["develop/builder"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "n")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "stop develop/builder",
                "reload configuration nightly Some(\"n\")",
                "start nightly/builder"
            ]
        );
        assert!(machine.is_pending());
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "develop/builder still runs"
        );

        daemon.live = live(&["nightly/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder"]);
        assert!(!machine.is_pending());
        assert_eq!(machine.running, ["nightly"]);
    }

    /// A machine in `develop` running `develop/builder`, then taken out of it while that is
    /// live: the drain is pending.
    fn draining_builder() -> (Machine, Recorder) {
        let mut daemon = building();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.live = live(&["develop/builder"]);
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"a\")",
                "start develop/builder",
                "stop develop/builder",
                "reload nothing"
            ]
        );
        assert!(machine.is_pending());
        (machine, daemon)
    }

    #[test]
    fn the_same_frame_again_during_a_drain_keeps_the_drain() {
        let (mut machine, mut daemon) = draining_builder();
        // A reconnect re-sends the assignment, and a refused credential retries no configuration.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert!(machine.is_pending());
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder"]);
        assert!(!machine.is_pending());
    }

    #[test]
    fn a_configuration_put_back_during_its_drain_waits_for_it_and_another_does_not() {
        let (mut machine, mut daemon) = draining_builder();
        // Put back beside `ops`: `ops` runs at once, `develop` waits for its drain.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a"), ("ops", "o")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            ["reload configuration ops Some(\"o\")", "start ops/builder"]
        );
        daemon.live = live(&["develop/builder", "ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "develop/builder still runs"
        );

        // Once it settled it loads as new, every one of its autostart services armed, and
        // `ops` runs on unread.
        daemon.live = live(&["ops/builder"]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "forget develop/builder",
                "reload configuration develop Some(\"a\"); keep configuration ops",
                "start develop/builder"
            ]
        );
        assert_eq!(machine.running, ["develop", "ops"]);
    }

    #[test]
    fn a_reapply_during_a_drain_reads_the_others_and_not_the_one_draining() {
        let (mut machine, mut daemon) = draining_builder();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a"), ("nightly", "n")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration nightly Some(\"n\")",
                "start nightly/builder"
            ]
        );
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "nightly/builder"]),
            autostart: names(&["develop/builder", "nightly/builder"]),
            ..Applied::default()
        });
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload configuration nightly Some(\"n\")"]);
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "forget develop/builder",
                "reload configuration develop Some(\"a\"); keep configuration nightly",
                "start develop/builder"
            ]
        );
    }

    #[test]
    fn a_reapply_reloads_the_held_configuration_even_unchanged() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/ticker"]),
                autostart: names(&["develop/ticker"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"], "no configuration yet");
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"a\")"]);
    }

    /// A recorder whose reloads apply `ticker` of each configuration the tests send, added and
    /// armed at start.
    fn ticking() -> Recorder {
        let tickers = names(&[
            "develop/ticker",
            "nightly/ticker",
            "ops/ticker",
            "媒体 builds/ticker",
        ]);
        Recorder {
            applies: Some(Applied {
                services: tickers.clone(),
                autostart: tickers.clone(),
                added: tickers,
                ..Applied::default()
            }),
            ..Recorder::default()
        }
    }

    #[test]
    fn leaving_stops_the_live_services() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["develop/ticker"]);
        machine.leave(&daemon);
        assert_eq!(daemon.calls(), ["stop develop/ticker"]);
    }

    /// [`ticking`], whose `daemon.afk` texts `jobs` and `jobs-2` import `@acme/jobs` and `notes`
    /// imports `@acme/notes`, neither installed.
    fn importing() -> Recorder {
        let imports = [
            ("jobs", "@acme/jobs"),
            ("jobs-2", "@acme/jobs"),
            ("notes", "@acme/notes"),
        ];
        Recorder {
            imports: imports
                .into_iter()
                .map(|(text, plugin)| (text.to_owned(), vec![plugin.to_owned()]))
                .collect(),
            ..ticking()
        }
    }

    /// An install that placed `plugin`.
    fn placed(plugin: &str) -> Vec<Installed> {
        vec![Installed {
            plugin: plugin.to_owned(),
            outcome: InstallOutcome::Placed("1.2.0".to_owned()),
        }]
    }

    /// An install of `plugin` that failed for `problem`.
    fn failed(plugin: &str, problem: &str) -> Vec<Installed> {
        vec![Installed {
            plugin: plugin.to_owned(),
            outcome: InstallOutcome::Failed(problem.to_owned()),
        }]
    }

    /// What the machine says it installs: the configuration and the plugins.
    fn installing(machine: &Machine) -> Option<(String, Vec<String>)> {
        machine
            .status()
            .installing
            .map(|install| (install.configuration, install.plugins))
    }

    /// The index's word on a name it does not list.
    const UNLISTED: &str =
        "no plugin named `@acme/jobs` is listed in the index at https://afkd.sh/plugins.json";

    #[test]
    fn a_save_importing_a_missing_plugin_installs_it_before_it_reloads() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["develop/ticker"]);

        // The save asks for the install and reloads nothing: `ticker` runs on.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);
        assert_eq!(
            installing(&machine),
            Some(("develop".to_owned(), names(&["@acme/jobs"])))
        );
        assert_eq!(machine.status().configurations, ["develop"]);
        assert_eq!(
            daemon.notes(),
            ["cloud: develop imports @acme/jobs, which is not installed; installing it"]
        );

        // A save during the install waits for it, and is the one reloaded once it ends.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs-2")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.applies = Some(Applied {
            services: names(&["develop/ticker", "develop/nightly"]),
            autostart: names(&["develop/ticker", "develop/nightly"]),
            added: names(&["develop/nightly"]),
            stale: names(&["develop/ticker"]),
            ..Applied::default()
        });
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        // Its added and changed services are the reload's to start and restart.
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"jobs-2\")"]
        );
        assert_eq!(daemon.notes(), ["cloud: installed @acme/jobs 1.2.0"]);
        assert_eq!((installing(&machine), machine.status().fault), (None, None));
    }

    #[test]
    fn a_machine_whose_first_frame_imports_a_missing_plugin_installs_it_then_arms_it() {
        // A machine that joins, or a daemon that restarts, starts from no configuration.
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);
        let status = machine.status();
        assert_eq!(status.configurations, Vec::<String>::new());
        assert_eq!(
            installing(&machine),
            Some(("develop".to_owned(), names(&["@acme/jobs"])))
        );

        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start develop/ticker"
            ]
        );
        assert_eq!(installing(&machine), None);
        assert_eq!(machine.status().configurations, ["develop"]);
    }

    #[test]
    fn a_configuration_put_in_during_a_drain_installs_its_plugin_at_once() {
        let (mut machine, mut daemon) = draining_builder();
        daemon
            .imports
            .insert("nightly-jobs".to_owned(), vec!["@acme/jobs".to_owned()]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "nightly-jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);

        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder"]);
        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration nightly Some(\"nightly-jobs\")",
                "start nightly/builder"
            ]
        );
        assert_eq!(machine.running, ["nightly"]);
    }

    #[test]
    fn a_refused_credential_during_an_install_stops_the_services_at_once() {
        // A revoked key, a frame for no configuration and a move each stop `develop/ticker` at
        // once, as without an install; a move runs `nightly`, which needs no plugin, at once.
        let moved = [
            "stop develop/ticker",
            "reload configuration nightly Some(\"b\")",
            "start nightly/ticker",
        ];
        let events = [
            (
                LinkEvent::Refused,
                &["stop develop/ticker", "reload nothing"][..],
            ),
            (
                LinkEvent::Assignment(no_configuration()),
                &["stop develop/ticker", "reload nothing"][..],
            ),
            (
                LinkEvent::Assignment(frame(&[("nightly", "b")])),
                &moved[..],
            ),
        ];
        for (event, at_once) in events {
            let shown = format!("{event:?}");
            let mut daemon = importing();
            let mut machine = machine();
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "a")])),
                &mut daemon,
            );
            daemon.live = live(&["develop/ticker"]);
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "jobs")])),
                &mut daemon,
            );
            daemon.calls();
            daemon.notes();

            machine.on_event(3, event, &mut daemon);
            assert_eq!(daemon.calls(), at_once, "{shown}");
            assert!(
                daemon.notes().contains(
                    &"cloud: develop is no longer this machine's configuration; its plugin \
                      install is not waited for"
                        .to_owned()
                ),
                "{shown}"
            );
            assert_eq!(installing(&machine), None, "{shown}");

            // Once `develop/ticker` settles, it is forgotten.
            daemon.live = live(&[]);
            machine.settle(&mut daemon);
            assert_eq!(daemon.calls(), ["forget develop/ticker"], "{shown}");

            // The install ends later: it reloads and starts nothing, and only records.
            daemon.installed.insert("@acme/jobs".to_owned());
            machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
            assert_eq!(daemon.calls(), Vec::<String>::new(), "{shown}");
            assert_eq!(machine.attempted.get("@acme/jobs"), Some(&None), "{shown}");
        }
    }

    #[test]
    fn a_move_during_an_install_waits_for_the_thread_and_then_installs_its_own() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);

        // Nothing is live, so the move switches at once, and its own plugin waits for the
        // thread in flight rather than starting a second one.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "notes")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            installing(&machine),
            Some(("nightly".to_owned(), names(&["@acme/notes"])))
        );

        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), ["install 3.2 @acme/notes"]);
        daemon.installed.insert("@acme/notes".to_owned());
        machine.on_installed(3, 2, placed("@acme/notes"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration nightly Some(\"notes\")",
                "start nightly/ticker"
            ]
        );
    }

    /// A machine running `媒体 builds`, whose save importing `@acme/jobs` failed to install it.
    fn failed_install() -> (Machine, Recorder) {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "a")])),
            &mut daemon,
        );
        daemon.live = live(&["媒体 builds/ticker"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls().last().map(String::as_str),
            Some("install 3.1 @acme/jobs")
        );
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        (machine, daemon)
    }

    #[test]
    fn a_plugin_that_fails_to_install_is_named_and_not_fetched_again() {
        let (mut machine, mut daemon) = failed_install();
        // The config before runs on: no reload, no stop, no restart.
        assert_eq!(daemon.calls(), Vec::<String>::new());
        let fault = format!(
            "媒体 builds's last save does not run, so it keeps running the one before: plugin \
             `@acme/jobs` could not be installed: {UNLISTED}"
        );
        assert_eq!(machine.status().fault.as_deref(), Some(fault.as_str()));
        assert_eq!(machine.status().configurations, ["媒体 builds"]);
        assert!(daemon.notes().contains(&format!("cloud: {fault}")));

        // A reconnect resends the same frame: nothing is fetched again.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(machine.status().fault.as_deref(), Some(fault.as_str()));
    }

    #[test]
    fn a_new_save_or_a_reload_tries_a_failed_plugin_again() {
        let (mut machine, mut daemon) = failed_install();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs-2")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.2 @acme/jobs"]);
        machine.on_installed(3, 2, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());

        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["install 3.3 @acme/jobs"]);
    }

    #[test]
    fn a_frame_changing_only_elsewhere_reads_that_configuration_alone_and_retries_no_plugin() {
        let both = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        let applied = placing(
            both.clone(),
            "develop",
            "orbit",
            &["nova", "orbit"],
            &["builder.2"],
        )
        .configurations;
        let services = names(&["develop/builder.0", "ops/builder"]);
        let nothing = BTreeMap::new();
        let unforced = |_: &str| false;

        // The other machine took up `builder.1`: `develop` alone is read again.
        let moved = placing(
            both.clone(),
            "develop",
            "orbit",
            &["nova", "orbit"],
            &["builder.1", "builder.2"],
        );
        assert_eq!(
            plan(&applied, &nothing, &services, &live(&[]), &moved, unforced),
            Plan {
                reload: names(&["develop"]),
                unchanged: names(&["ops"]),
                ..Plan::default()
            }
        );
        // The same machines and copies, in another order, are the same frame.
        let reordered = placing(both, "develop", "orbit", &["orbit", "nova"], &["builder.2"]);
        assert_eq!(
            plan(
                &applied,
                &nothing,
                &services,
                &live(&[]),
                &reordered,
                unforced
            ),
            Plan {
                unchanged: names(&["develop", "ops"]),
                ..Plan::default()
            }
        );

        // A configuration whose plugin failed to install is not fetched again for a frame that
        // places its copies anew, its files the same, but its kept config is placed as the frame
        // says, and the word on it stands.
        let (mut machine, mut daemon) = failed_install();
        let fault = machine.status().fault;
        let placed = placing(
            frame(&[("媒体 builds", "jobs")]),
            "媒体 builds",
            "orbit",
            &["nova", "orbit"],
            &["ticker"],
        );
        // The reload keeps the last good config, as the daemon's does, and says so.
        if let Some(applies) = &mut daemon.applies {
            applies.faults.insert(
                "媒体 builds".to_owned(),
                ConfigurationFault {
                    why: String::new(),
                    lines: Vec::new(),
                    kept: true,
                },
            );
        }
        machine.on_event(3, LinkEvent::Assignment(placed), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [format!(
                "refuse configuration 媒体 builds: plugin `@acme/jobs` could not be installed: \
                 {UNLISTED} (orbit of nova, orbit; elsewhere ticker)"
            )]
        );
        assert_eq!(machine.status().fault, fault);
    }

    #[test]
    fn a_source_that_installs_another_name_is_not_fetched_again() {
        // The install says it placed a plugin, and the import still misses: a fault, no loop.
        for outcome in [
            InstallOutcome::Placed("1.2.0".to_owned()),
            InstallOutcome::Present,
        ] {
            let mut daemon = importing();
            let mut machine = machine();
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "jobs")])),
                &mut daemon,
            );
            daemon.calls();
            let results = vec![Installed {
                plugin: "@acme/jobs".to_owned(),
                outcome: outcome.clone(),
            }];
            machine.on_installed(3, 1, results, &mut daemon);
            assert_eq!(daemon.calls(), Vec::<String>::new(), "{outcome:?}");
            assert_eq!(
                machine.status().fault.as_deref(),
                Some("develop does not run: plugin `@acme/jobs` is not installed"),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn a_refused_reload_is_the_fault_and_a_good_one_clears_it() {
        let refusal = "tools/tools.afk:4:3: error: unknown setting \"evrey\" for \
                       service(interval)";
        let mut daemon = Recorder {
            refusal: refusal.to_owned(),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = |text: &str| LinkEvent::Assignment(frame(&[("develop", text)]));

        // A first configuration that does not load does not run.
        machine.on_event(3, develop("a"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!("develop does not run: {refusal}"))
        );
        // Taken out of it, the word on it goes.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(machine.status().fault, None);

        // A save that loads clears it; one that does not keeps the one before running.
        machine.on_event(3, develop("a"), &mut daemon);
        assert!(machine.status().fault.is_some());
        daemon.applies = ticking().applies;
        machine.on_event(3, develop("b"), &mut daemon);
        assert_eq!(machine.status().fault, None);
        daemon.applies = None;
        machine.on_event(3, develop("c"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: \
                 {refusal}"
            ))
        );
        // A frame for no configuration applies, and clears it.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(machine.status().fault, None);
    }

    #[test]
    fn a_configuration_the_reload_faults_is_the_fault_and_kept_says_what_runs() {
        let why = "daemon.afk:5:9: error: invalid duration `soon` — 監視";
        let faulted = |kept: bool, services: &[&str]| Applied {
            services: names(services),
            faults: BTreeMap::from([(
                "develop".to_owned(),
                ConfigurationFault {
                    why: why.to_owned(),
                    lines: vec![why.to_owned()],
                    kept,
                },
            )]),
            ..Applied::default()
        };
        let mut daemon = Recorder {
            applies: Some(faulted(false, &[])),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = |text: &str| LinkEvent::Assignment(frame(&[("develop", text)]));

        // An applied reload that runs nothing of the configuration: it does not run, and the
        // machine runs no configuration.
        machine.on_event(3, develop("a"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!("develop does not run: {why}"))
        );
        assert_eq!(machine.status().configurations, Vec::<String>::new());

        // One that runs it, then a save it keeps the one before for.
        daemon.applies = ticking().applies;
        machine.on_event(3, develop("b"), &mut daemon);
        assert_eq!(machine.status().fault, None);
        daemon.applies = Some(faulted(true, &["develop/ticker"]));
        machine.on_event(3, develop("c"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: {why}"
            ))
        );
        assert_eq!(machine.status().configurations, ["develop"]);
    }

    #[test]
    fn an_install_that_ends_after_a_leave_or_of_an_old_ticket_is_dropped() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.installed.insert("@acme/jobs".to_owned());

        // Of a link already replaced, or a ticket not in flight: nothing is taken.
        machine.on_installed(2, 1, placed("@acme/jobs"), &mut daemon);
        machine.on_installed(3, 7, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert!(installing(&machine).is_some());
        assert!(machine.attempted.is_empty());

        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start develop/ticker"
            ]
        );
    }

    #[test]
    fn a_frame_of_two_faults_only_the_one_that_does_not_run_and_arms_the_other() {
        let why = "daemon.afk:5:9: error: invalid duration `soon` — 運用";
        let fault = |why: &str, kept: bool| ConfigurationFault {
            why: why.to_owned(),
            lines: vec![why.to_owned()],
            kept,
        };
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/builder"]),
                autostart: names(&["develop/builder"]),
                added: names(&["develop/builder"]),
                faults: BTreeMap::from([("ops".to_owned(), fault(why, false))]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let sent = |develop: &str, ops: &str| {
            LinkEvent::Assignment(frame(&[("develop", develop), ("ops", ops)]))
        };

        // Both are sent and `ops` does not load: `develop` runs, and the fault names `ops` alone.
        machine.on_event(3, sent("// 監視\n", "soon"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"// 監視\\n\"); reload configuration ops \
                 Some(\"soon\")",
                "start develop/builder"
            ]
        );
        let line = format!("ops does not run: {why}");
        assert_eq!(machine.status().fault.as_deref(), Some(line.as_str()));
        assert_eq!(machine.status().configurations, ["develop"]);
        assert_eq!(daemon.notes(), [format!("cloud: {line}")]);

        // A save that mends `ops` reads `ops` alone: the reload adds and arms its service, and
        // both run.
        daemon.live = live(&["develop/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "ops/builder"]),
            autostart: names(&["develop/builder", "ops/builder"]),
            added: names(&["ops/builder"]),
            ..Applied::default()
        });
        machine.on_event(3, sent("// 監視\n", "1h"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["keep configuration develop; reload configuration ops Some(\"1h\")"]
        );
        assert_eq!(machine.status().fault, None);
        assert_eq!(machine.status().configurations, ["develop", "ops"]);

        // A save that breaks both keeps each running on the one before, each line said.
        let other = "daemon.afk:2:1: error: unknown setting `evrey` — 監視";
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "ops/builder"]),
            faults: BTreeMap::from([
                ("develop".to_owned(), fault(other, true)),
                ("ops".to_owned(), fault(why, true)),
            ]),
            ..Applied::default()
        });
        machine.on_event(3, sent("evrey", "soon"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: {other}; \
                 ops's last save does not run, so it keeps running the one before: {why}"
            ))
        );
        assert_eq!(machine.status().configurations, ["develop", "ops"]);
    }

    #[test]
    fn a_plugin_missing_in_one_configuration_installs_while_the_other_loads_then_refuses_it() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a"), ("ops", "jobs")])),
            &mut daemon,
        );
        // `develop` loads at once; `ops` waits for its plugin, running nothing yet.
        assert_eq!(
            daemon.calls(),
            [
                "install 3.1 @acme/jobs",
                "reload configuration develop Some(\"a\")",
                "start develop/ticker"
            ]
        );
        assert_eq!(
            installing(&machine),
            Some(("ops".to_owned(), names(&["@acme/jobs"])))
        );
        assert_eq!(machine.status().configurations, ["develop"]);
        assert_eq!(
            daemon.notes(),
            ["cloud: ops imports @acme/jobs, which is not installed; installing it"]
        );

        // A save in `develop` meanwhile is read at once, and says nothing of the install again.
        daemon.live = live(&["develop/ticker"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/ticker"]),
            autostart: names(&["develop/ticker"]),
            stale: names(&["develop/ticker"]),
            ..Applied::default()
        });
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "b"), ("ops", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"b\")"]);
        assert_eq!(daemon.notes(), Vec::<String>::new());
        assert!(installing(&machine).is_some());

        // It cannot be installed: `ops` is refused for it alone, and `develop` runs on unread.
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "ops does not run: plugin `@acme/jobs` could not be installed: {UNLISTED}"
            ))
        );
        assert_eq!(machine.status().configurations, ["develop"]);
    }

    #[test]
    fn plugins_missing_in_two_configurations_install_together_and_refuse_both_unreloaded() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "notes"), ("ops", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs @acme/notes"]);
        assert_eq!(
            installing(&machine),
            Some((
                "develop, ops".to_owned(),
                names(&["@acme/jobs", "@acme/notes"])
            ))
        );
        assert_eq!(
            daemon.notes(),
            [
                "cloud: develop, ops import @acme/jobs, @acme/notes, which are not installed; \
                 installing them"
            ]
        );

        // Neither can be installed: nothing reloads, and each says why.
        let mut results = failed("@acme/jobs", UNLISTED);
        results.extend(failed("@acme/notes", "the source is gone"));
        machine.on_installed(3, 1, results, &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop does not run: plugin `@acme/notes` could not be installed: the source \
                 is gone; ops does not run: plugin `@acme/jobs` could not be installed: \
                 {UNLISTED}"
            ))
        );
        assert_eq!(machine.status().configurations, Vec::<String>::new());
    }

    /// The frame of an organization not paid for, as the server sends it.
    fn unpaid() -> Assignment {
        Assignment {
            unpaid: true,
            ..no_configuration()
        }
    }

    /// The note of an organization that turned unpaid.
    const NOT_PAID: &str = "cloud: acme is not paid for; this machine runs nothing until it is";

    #[test]
    fn an_unpaid_frame_keeps_the_plugins_until_a_copy_placed_elsewhere_settled() {
        let (mut machine, mut daemon) = vega_coming_up();
        daemon.mark("@acme/jobs", "acme");
        // Unpaid once every run but the leaving copy's finished: both configurations go at once,
        // and the plugin stays while that run is in flight.
        daemon.live = live(&["develop/builder.1"]);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"]);
        assert!(machine.is_pending());

        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            ["forget develop/builder.1", "uninstall @acme/jobs"]
        );
        assert!(!machine.is_pending());
    }

    #[test]
    fn an_unpaid_frame_drains_then_drops_the_config_and_its_plugins_and_a_paid_one_runs_again() {
        let mut daemon = importing();
        let mut machine = machine();
        let develop = frame(&[("develop", "jobs")]);
        machine.on_event(3, LinkEvent::Assignment(develop.clone()), &mut daemon);
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "install 3.1 @acme/jobs",
                "reload configuration develop Some(\"jobs\")",
                "start develop/ticker"
            ]
        );
        daemon.notes();

        // Unpaid while `ticker` runs: stop it, run nothing, and keep the plugin until it settles.
        daemon.live = live(&["develop/ticker"]);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["stop develop/ticker", "reload nothing"]);
        assert!(machine.is_pending());
        assert_eq!(daemon.notes(), [NOT_PAID]);
        let status = machine.status();
        assert_eq!((status.unpaid, status.configurations), (true, Vec::new()));
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "ticker still runs");

        // Once its run finished, the service goes, then the plugin placed for it.
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            ["forget develop/ticker", "uninstall @acme/jobs"]
        );
        assert_eq!(
            daemon.notes(),
            ["cloud: removed @acme/jobs, installed for acme's configurations"]
        );
        daemon.installed.remove("@acme/jobs");

        // Unpaid again, even with configurations in the frame, is no news: nothing runs.
        let unpaid_develop = Assignment {
            unpaid: true,
            ..develop.clone()
        };
        machine.on_event(3, LinkEvent::Assignment(unpaid_develop), &mut daemon);
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"], "the reapply alone");
        assert_eq!(daemon.notes(), Vec::<String>::new());
        assert!(machine.status().unpaid);

        // Paid again: the configuration installs its plugin anew, then runs.
        machine.on_event(3, LinkEvent::Assignment(develop), &mut daemon);
        assert_eq!(daemon.calls(), ["install 3.2 @acme/jobs"]);
        assert_eq!(
            daemon.notes(),
            [
                "cloud: acme is paid for again",
                "cloud: develop imports @acme/jobs, which is not installed; installing it"
            ]
        );
        assert!(!machine.status().unpaid);
        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 2, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start develop/ticker"
            ]
        );
        assert_eq!(machine.status().configurations, ["develop"]);
    }

    /// The frame of a machine in no pool, as the server sends it.
    fn unpooled() -> Assignment {
        Assignment {
            unpooled: true,
            ..no_configuration()
        }
    }

    /// The note of a machine that turned out of every pool.
    const NO_POOL: &str = "cloud: orbit-日本 is in no pool of acme; it runs nothing until it is added to one on https://app.afkd.sh";

    #[test]
    fn an_unpooled_frame_says_so_once_runs_nothing_and_a_pooled_one_runs_silently() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(3, LinkEvent::Assignment(unpooled()), &mut daemon);
        assert_eq!(daemon.notes(), [NO_POOL]);
        assert!(machine.status().unpooled);
        assert!(!machine.status().unpaid);

        // The same frame again, as a reconnect resends it, and a reapply say nothing.
        daemon.calls();
        machine.on_event(3, LinkEvent::Assignment(unpooled()), &mut daemon);
        machine.reapply(&mut daemon);
        assert_eq!(daemon.notes(), Vec::<String>::new());
        assert!(machine.status().unpooled);

        // Added to a pool: its configuration runs, with no note.
        daemon.calls();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"a\")",
                "start develop/ticker"
            ]
        );
        assert_eq!(daemon.notes(), Vec::<String>::new());
        assert!(!machine.status().unpooled);
        assert_eq!(machine.status().configurations, ["develop"]);

        // Taken out of its last pool: it stops, the line comes again, and no plugin goes.
        daemon.live = live(&["develop/ticker"]);
        machine.on_event(3, LinkEvent::Assignment(unpooled()), &mut daemon);
        assert_eq!(daemon.calls(), ["stop develop/ticker", "reload nothing"]);
        assert_eq!(daemon.notes(), [NO_POOL]);
        assert!(machine.status().unpooled);
        assert_eq!(machine.status().configurations, Vec::<String>::new());

        // A refused credential says nothing of pools: the flag stays, and the line is not said.
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert!(machine.status().unpooled);
        assert_eq!(
            daemon.notes(),
            ["cloud: https://app.afkd.sh refused this machine's credential; it runs nothing"]
        );
    }

    #[test]
    fn an_install_that_ends_while_unpaid_removes_what_it_placed() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);

        // Nothing runs yet, so nothing drains, and the install is waited for no more.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(installing(&machine), None);
        daemon.notes();
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), ["uninstall @acme/jobs"], "and no reload");
        assert_eq!(
            daemon.notes(),
            [
                "cloud: installed @acme/jobs 1.2.0",
                "cloud: removed @acme/jobs, installed for acme's configurations"
            ]
        );
    }

    #[test]
    fn a_plugin_whose_removal_is_refused_stays_and_is_not_tried_again() {
        let why = "plugin `@acme/jobs` is still imported by the config — \
                   `/home/orbit/.config/afkd/daemon.afk:2` imports `@acme/jobs`; take the \
                   `import` out first, then try again";
        let mut daemon = importing();
        daemon
            .pinned
            .insert("@acme/jobs".to_owned(), why.to_owned());
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        daemon.calls();
        daemon.notes();

        // Nothing is live, so the config goes at once, and the plugin with it.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing", "uninstall @acme/jobs"]);
        assert_eq!(
            daemon.notes(),
            [
                NOT_PAID.to_owned(),
                format!("cloud: @acme/jobs could not be removed: {why}")
            ]
        );
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"]);
    }

    #[test]
    fn a_plugin_an_earlier_daemon_installed_for_the_organization_goes_when_it_is_not_paid_for() {
        let why = "plugin `@acme/pinned` is still imported by the config — \
                   `/home/orbit/.config/afkd/daemon.afk:3` imports `@acme/pinned`; take the \
                   `import` out first, then try again";
        let mut daemon = ticking();
        daemon
            .pinned
            .insert("@acme/pinned".to_owned(), why.to_owned());
        // Placed by the process before this one, which this machine never saw install anything.
        daemon.mark("@acme/jobs", "acme");
        daemon.mark("@acme/notes", "zz99");
        daemon.mark("@acme/pinned", "acme");
        let mut machine = machine();
        let refused = format!("cloud: @acme/pinned could not be removed: {why}");

        // Only the plugins marked for this organization go; a refused one stays, said why.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["uninstall @acme/jobs", "uninstall @acme/pinned"]
        );
        assert_eq!(
            daemon.notes(),
            [
                NOT_PAID.to_owned(),
                "cloud: removed @acme/jobs, installed for acme's configurations".to_owned(),
                refused.clone()
            ]
        );

        // The refused one is not tried again while the organization stays unpaid.
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"]);
        assert_eq!(daemon.notes(), Vec::<String>::new());

        // Turning unpaid anew tries it once more.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(daemon.notes(), ["cloud: acme is paid for again"]);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["uninstall @acme/pinned"]);
        assert_eq!(daemon.notes(), [NOT_PAID.to_owned(), refused]);
    }

    #[test]
    fn a_refused_credential_keeps_the_word_on_payment() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.notes(), [NOT_PAID]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert!(
            !daemon.notes().iter().any(|note| note.contains("paid for")),
            "a refused credential is not a payment"
        );
        assert!(machine.status().unpaid);
    }

    /// A server no open reaches.
    struct NoServer;

    impl Connect for NoServer {
        fn open(&self, _: &str, _: &str) -> Result<Box<dyn Session>, OpenFault> {
            Err(OpenFault::Unreachable(
                "Connection refused (os error 111)".to_owned(),
            ))
        }
    }

    #[test]
    fn the_status_follows_the_link() {
        // A link that could not be set up waits from the start, and says why.
        let unset = machine().status();
        assert_eq!(unset.link, LinkState::Waiting);
        assert_eq!(
            unset.reason.as_deref(),
            Some("the link's TLS could not be set up")
        );

        let mut daemon = ticking();
        let mut machine = Machine::start(
            machine().membership,
            3,
            Some(Arc::new(NoServer)),
            Arc::new(FakeClock::new([])),
            Arc::new(Feed::new()),
            |_, _| {},
        );
        assert_eq!(
            machine.status(),
            CloudStatus {
                server: "https://app.afkd.sh".to_owned(),
                link: LinkState::Connecting,
                configurations: Vec::new(),
                live_machines: BTreeMap::new(),
                assigned: false,
                reason: None,
                since_ms: machine.since_ms,
                fault: None,
                installing: None,
                unpaid: false,
                unpooled: false,
                problems: Vec::new(),
            }
        );

        // A second failure keeps the time the link began to wait, and says the newer reason.
        machine.on_event(
            3,
            LinkEvent::Lost("Connection refused (os error 111)".to_owned()),
            &mut daemon,
        );
        assert_eq!(machine.status().link, LinkState::Waiting);
        machine.since_ms = 1;
        machine.on_event(
            3,
            LinkEvent::Lost("the server closed the link: 媒体 restarting".to_owned()),
            &mut daemon,
        );
        let waiting = machine.status();
        assert_eq!(
            waiting.reason.as_deref(),
            Some("the server closed the link: 媒体 restarting")
        );
        assert_eq!(waiting.since_ms, 1);

        // Linked, the reason goes; the frame gives the configuration.
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        assert!(!machine.status().assigned, "linked, but sent nothing yet");
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "// 監視\n")])),
            &mut daemon,
        );
        let linked = machine.status();
        assert_eq!(
            (linked.link, linked.reason.as_deref(), linked.since_ms > 1),
            (LinkState::Connected, None, true)
        );
        assert_eq!(
            (linked.configurations.clone(), linked.assigned),
            (vec!["媒体 builds".to_owned()], true)
        );

        // An event of a replaced link changes nothing.
        machine.on_event(2, LinkEvent::Refused, &mut daemon);
        assert_eq!(machine.status(), linked);

        daemon.live = live(&["媒体 builds/ticker"]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        let refused = machine.status();
        assert_eq!((refused.link, refused.reason), (LinkState::Refused, None));
    }

    /// Each problem of `machine`'s status: its kind, title and lines.
    fn problems(machine: &Machine) -> Vec<(ProblemKind, String, Vec<String>)> {
        machine
            .status()
            .problems
            .into_iter()
            .map(|problem| (problem.kind, problem.what, problem.lines))
            .collect()
    }

    #[test]
    fn a_config_with_two_errors_is_one_problem_heading_both_until_a_save_of_it_loads() {
        let findings = [
            "daemon.afk:4:3: error: unknown setting \"evrey\" for service(interval)",
            "jobs/ジョブ.afk:7:5: error: `sya` is not defined — 監視",
        ];
        let faulted = |kept: bool, services: &[&str]| Applied {
            services: names(services),
            faults: BTreeMap::from([(
                "develop".to_owned(),
                ConfigurationFault {
                    why: findings[0].to_owned(),
                    lines: findings.map(str::to_owned).to_vec(),
                    kept,
                },
            )]),
            ..Applied::default()
        };
        let mut daemon = Recorder {
            applies: Some(faulted(false, &[])),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = |text: &str| LinkEvent::Assignment(frame(&[("develop", text)]));

        machine.on_event(3, develop("a"), &mut daemon);
        assert_eq!(
            problems(&machine),
            [(
                ProblemKind::Config,
                "The config of develop does not load".to_owned(),
                findings.map(str::to_owned).to_vec()
            )]
        );
        // The line `afkd cloud`'s row says is the first finding's, as before.
        assert_eq!(
            machine.status().fault,
            Some(format!("develop does not run: {}", findings[0]))
        );

        // A save that loads clears it; one that does not, kept running the one before, says so.
        daemon.applies = ticking().applies;
        machine.on_event(3, develop("b"), &mut daemon);
        assert_eq!(problems(&machine), Vec::new());
        daemon.applies = Some(faulted(true, &["develop/ticker"]));
        machine.on_event(3, develop("c"), &mut daemon);
        let [(_, _, lines)] = problems(&machine).try_into().unwrap();
        assert_eq!(
            lines,
            [
                findings[0],
                findings[1],
                "It keeps running the save before."
            ]
        );

        // Taken out of the configuration, its problem goes.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(problems(&machine), Vec::new());
    }

    #[test]
    fn a_plugin_that_cannot_be_installed_is_a_plugin_problem_naming_it() {
        let (machine, _) = failed_install();
        assert_eq!(
            problems(&machine),
            [(
                ProblemKind::Plugin,
                "A plugin of 媒体 builds cannot be installed".to_owned(),
                vec![
                    format!("plugin `@acme/jobs` could not be installed: {UNLISTED}"),
                    "It keeps running the save before.".to_owned(),
                ]
            )]
        );
    }

    #[test]
    fn an_installed_plugin_that_does_not_load_is_a_config_problem_until_a_read_loads() {
        let manifest = "plugin manifest: /srv/afkd/plugins/@acme/jobs/afkd-plugin.toml: TOML \
                        parse error at line 1, column 6: expected `=`";
        let mut daemon = Recorder {
            refusal: manifest.to_owned(),
            ..Recorder::default()
        };
        let mut machine = machine();
        let sent = |develop: &str| {
            LinkEvent::Assignment(frame(&[("develop", develop), ("媒体-builds", "b")]))
        };
        // The reload's discovery refuses the manifest: every configuration read says so.
        machine.on_event(3, sent("a"), &mut daemon);
        let config = |name: &str| {
            (
                ProblemKind::Config,
                format!("The config of {name} does not load"),
                vec![manifest.to_owned()],
            )
        };
        assert_eq!(
            problems(&machine),
            [config("develop"), config("媒体-builds")]
        );
        assert!(problems(&machine)[0].2[0].contains("@acme/jobs"));

        // The plugin fixed, a save reads again and loads: the problems go.
        daemon.applies = ticking().applies;
        machine.on_event(3, sent("a2"), &mut daemon);
        assert_eq!(problems(&machine), Vec::new());
    }

    #[test]
    fn a_plugin_whose_removal_is_refused_is_a_daemon_problem() {
        let why = "plugin `@acme/jobs` is still imported by the config";
        let mut daemon = importing();
        daemon
            .pinned
            .insert("@acme/jobs".to_owned(), why.to_owned());
        daemon.mark("@acme/jobs", "acme");
        let mut machine = machine();
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(
            problems(&machine),
            [(
                ProblemKind::Daemon,
                "The daemon logged an error".to_owned(),
                vec![format!("cloud: @acme/jobs could not be removed: {why}")]
            )]
        );
    }

    /// The server's `n`th call on a link, asking for `verb` of `configuration`'s `name`.
    fn call(n: u32, configuration: &str, name: &str, verb: ServiceVerb) -> LinkEvent {
        LinkEvent::Service(ServiceCall {
            id: format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}"),
            configuration: configuration.to_owned(),
            name: name.to_owned(),
            verb,
        })
    }

    /// The answers queued for the link since it last took the feed's frames, as their text.
    fn answers(machine: &Machine) -> Vec<String> {
        machine
            .feed
            .pending()
            .into_iter()
            .filter(|frame| frame.starts_with(r#"{"answer":"#))
            .collect()
    }

    /// The answer to the `n`th call that says `key`, `done` or `refused`, with `line`.
    fn answered(n: u32, key: &str, line: &str) -> String {
        let id = format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}");
        let line = serde_json::to_string(line).unwrap();
        format!(r#"{{"answer":{{"id":"{id}","{key}":{line}}}}}"#)
    }

    /// A machine, `orbit`, running `develop` beside `nova`, which wins `builder.2`: `orbit` runs
    /// `builder.0` and `builder.1`, its `writer`, and the base `pool.0` of the pool of its own
    /// machine, beside `ops`, which runs a `builder.0` of its own; all live, the pool with a copy
    /// it minted, `pool.3`.
    fn building_copies() -> (Machine, Recorder) {
        let services = names(&[
            "develop/builder.0",
            "develop/builder.1",
            "develop/pool.0",
            "develop/writer",
            "ops/builder.0",
        ]);
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: services.clone(),
                autostart: services.clone(),
                added: services,
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let both = frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")]);
        machine.on_event(
            3,
            LinkEvent::Assignment(placing(both, "develop", "orbit", &["nova", "orbit"], &[])),
            &mut daemon,
        );
        daemon.calls();
        daemon.notes();
        daemon.live = live(&[
            "develop/builder.0",
            "develop/builder.1",
            "develop/pool.0",
            "develop/pool.3",
            "develop/writer",
            "ops/builder.0",
        ]);
        answers(&machine);
        (machine, daemon)
    }

    #[test]
    fn a_service_frame_addresses_its_configurations_copies_and_no_other() {
        let (mut machine, mut daemon) = building_copies();
        // A stop of `develop`'s builder stops both its copies here, and not `ops`'s builder.
        machine.on_event(
            3,
            call(1, "develop", "builder", ServiceVerb::Stop),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            ["control stop develop/builder.0 develop/builder.1"]
        );
        assert_eq!(
            answers(&machine),
            [answered(1, "done", "stopped (builder.0, builder.1)")]
        );
        assert_eq!(
            daemon.notes(),
            ["cloud: https://app.afkd.sh asks to stop develop's builder"],
            "the daemon log says who asked for what"
        );

        // A start and a restart send their own verbs, and one service is named alone.
        machine.on_event(
            3,
            call(2, "develop", "builder", ServiceVerb::Start),
            &mut daemon,
        );
        machine.on_event(
            3,
            call(3, "develop", "writer", ServiceVerb::Restart),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "control start develop/builder.0 develop/builder.1",
                "control restart develop/writer"
            ]
        );
        assert_eq!(
            answers(&machine),
            [
                answered(2, "done", "armed (builder.0, builder.1)"),
                answered(3, "done", "restarted")
            ]
        );

        // The pool's base and the copy it minted both stop; a name is matched as the
        // configuration folds it, and one copy named is that copy alone.
        machine.on_event(
            3,
            call(4, "develop", "pool", ServiceVerb::Stop),
            &mut daemon,
        );
        machine.on_event(
            3,
            call(5, "develop", "Builder.1", ServiceVerb::Stop),
            &mut daemon,
        );
        machine.on_event(3, call(6, "ops", "builder", ServiceVerb::Stop), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "control stop develop/pool.0 develop/pool.3",
                "control stop develop/builder.1",
                "control stop ops/builder.0"
            ]
        );
        assert_eq!(
            answers(&machine),
            [
                answered(4, "done", "stopped (pool.0, pool.3)"),
                answered(5, "done", "stopped"),
                answered(6, "done", "stopped")
            ]
        );
    }

    #[test]
    fn a_copy_placed_on_another_machine_is_not_addressed() {
        let (mut machine, mut daemon) = vega_coming_up();
        answers(&machine);
        daemon.notes();
        // `develop/builder.1` is placed on `vega` and still finishes its run here: a stop
        // reaches the copy that stays alone.
        machine.on_event(
            3,
            call(1, "develop", "builder", ServiceVerb::Stop),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["control stop develop/builder.0"]);
        assert_eq!(answers(&machine), [answered(1, "done", "stopped")]);
    }

    /// A machine, `orbit`, running `develop` beside `nova`, which holds the `n(4)` pool's base
    /// `pool.0`: `orbit` runs only its `writer`. Its reload line is [`pool_reload`].
    fn asked_for_copies() -> (Machine, Recorder) {
        let mut daemon = Recorder {
            applies: Some(applied_building(&[])),
            ..Recorder::default()
        };
        let mut machine = machine();
        let sent = placing(
            frame(&[("develop", "// 監視\n")]),
            "develop",
            "orbit",
            &["nova", "orbit"],
            &[],
        );
        machine.on_event(3, LinkEvent::Assignment(sent), &mut daemon);
        daemon.calls();
        daemon.notes();
        daemon.live = live(&["develop/writer"]);
        answers(&machine);
        (machine, daemon)
    }

    /// What a reload of `asked_for_copies`'s `develop` applies when it builds the pool `copies`
    /// beside the `writer`: each one added, none armed at start, the pool of `pool.0` an `n(4)`
    /// that this machine does not hold the base of.
    fn applied_building(copies: &[&str]) -> Applied {
        let mut services = names(&["develop/writer"]);
        services.extend(names(copies));
        Applied {
            services,
            autostart: names(&["develop/writer"]),
            pools: BTreeMap::from([("develop/pool.0".to_owned(), 4)]),
            added: names(copies),
            ..Applied::default()
        }
    }

    /// The line the [`Recorder`] keeps of a read of `asked_for_copies`'s `develop`, `asking`
    /// the pool copies the server asked for.
    fn pool_reload(asking: &str) -> String {
        format!(
            "reload configuration develop {:?} (orbit of nova, orbit){asking}",
            Some("// 監視\n")
        )
    }

    #[test]
    fn a_start_of_a_pool_copy_reads_its_configuration_with_the_ask_then_arms_the_copy() {
        let (mut machine, mut daemon) = asked_for_copies();
        daemon.applies = Some(applied_building(&["develop/pool.3"]));
        machine.on_event(
            3,
            call(1, "develop", "pool.3", ServiceVerb::Start),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                pool_reload(" asking pool.3"),
                "control start develop/pool.3".to_owned()
            ],
            "the configuration is read with the ask before the copy is armed"
        );
        assert_eq!(answers(&machine), [answered(1, "done", "armed")]);
        assert_eq!(
            daemon.notes(),
            ["cloud: https://app.afkd.sh asks to start develop's pool.3"]
        );
        assert_eq!(
            machine.asked,
            BTreeMap::from([("develop".to_owned(), BTreeSet::from(["pool.3".to_owned()]))])
        );
        assert_eq!(
            machine.pooled,
            BTreeMap::from([("develop/pool.3".to_owned(), 4)]),
            "the copy knows the N of a pool whose base this machine does not hold"
        );
    }

    #[test]
    fn a_pool_base_the_machine_holds_is_a_pool_copy_of_its_n_and_a_service_that_is_none_is_not() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                pools: BTreeMap::from([("develop/pool.0".to_owned(), 4)]),
                ..applied_building(&["develop/pool.0"])
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let sent = placing(
            frame(&[("develop", "// 監視\n")]),
            "develop",
            "orbit",
            &["orbit"],
            &[],
        );
        machine.on_event(3, LinkEvent::Assignment(sent), &mut daemon);
        assert_eq!(
            machine.pooled,
            BTreeMap::from([("develop/pool.0".to_owned(), 4)]),
            "the base is marked, and the `writer` is no pool"
        );
    }

    #[test]
    fn a_stop_of_a_pool_copy_stops_it_then_reads_its_configuration_without_the_ask() {
        let (mut machine, mut daemon) = asked_for_copies();
        daemon.applies = Some(applied_building(&["develop/pool.3"]));
        machine.on_event(
            3,
            call(1, "develop", "pool.3", ServiceVerb::Start),
            &mut daemon,
        );
        daemon.calls();
        answers(&machine);
        daemon.live = live(&["develop/writer", "develop/pool.3"]);

        // The read that no longer builds the copy orphans it, still running.
        daemon.applies = Some(Applied {
            orphaned: names(&["develop/pool.3"]),
            ..applied_building(&[])
        });
        machine.on_event(
            3,
            call(2, "develop", "pool.3", ServiceVerb::Stop),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "control stop develop/pool.3".to_owned(),
                pool_reload(""),
                "stop develop/pool.3".to_owned()
            ],
            "the stop is sent, then the configuration is read without the ask"
        );
        assert_eq!(answers(&machine), [answered(2, "done", "stopped")]);
        assert!(machine.asked.is_empty());
        assert_eq!(
            machine.leaving,
            BTreeSet::from(["develop/pool.3".to_owned()])
        );
        assert_eq!(
            machine.pooled,
            BTreeMap::from([("develop/pool.3".to_owned(), 4)]),
            "the copy is a pool copy until its run has finished"
        );

        // Once its run ended, it is forgotten.
        daemon.live = live(&["develop/writer"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/pool.3"]);
        assert!(machine.pooled.is_empty());
    }

    #[test]
    fn a_start_of_a_base_a_name_that_is_no_copy_or_a_copy_the_read_builds_none_of_is_refused() {
        let (mut machine, mut daemon) = asked_for_copies();
        machine.on_event(
            3,
            call(1, "develop", "pool.0", ServiceVerb::Start),
            &mut daemon,
        );
        machine.on_event(
            3,
            call(2, "develop", "builder", ServiceVerb::Start),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "nothing is read for a base or a name that is no copy"
        );
        assert!(machine.asked.is_empty());

        machine.on_event(
            3,
            call(3, "develop", "pool.4", ServiceVerb::Start),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [pool_reload(" asking pool.4")],
            "a copy is read for, and nothing is armed when it is not built"
        );
        assert!(machine.asked.is_empty(), "the ask is forgotten");
        assert_eq!(
            answers(&machine),
            [
                answered(
                    1,
                    "refused",
                    "this machine runs no copy of develop's pool.0"
                ),
                answered(
                    2,
                    "refused",
                    "this machine runs no copy of develop's builder"
                ),
                answered(
                    3,
                    "refused",
                    "this machine runs no copy of develop's pool.4"
                ),
            ]
        );
    }

    #[test]
    fn a_configuration_that_leaves_the_frame_forgets_the_copies_asked_of_it() {
        let (mut machine, mut daemon) = asked_for_copies();
        daemon.applies = Some(applied_building(&["develop/pool.3"]));
        machine.on_event(
            3,
            call(1, "develop", "pool.3", ServiceVerb::Start),
            &mut daemon,
        );
        assert!(!machine.asked.is_empty());
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("ops", "// 運用\n")])),
            &mut daemon,
        );
        assert!(machine.asked.is_empty());
    }

    #[test]
    fn a_service_frame_of_a_configuration_not_run_or_a_service_with_no_copy_is_refused() {
        let why = "daemon.afk:5:9: error: invalid duration `soon` — 監視";
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/writer"]),
                autostart: names(&["develop/writer"]),
                added: names(&["develop/writer"]),
                faults: BTreeMap::from([(
                    "nightly".to_owned(),
                    ConfigurationFault {
                        why: why.to_owned(),
                        lines: vec![why.to_owned()],
                        kept: false,
                    },
                )]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "// 監視\n"), ("nightly", "// 夜\n")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["develop/writer"]);
        answers(&machine);

        // A configuration the machine is not in, one whose config does not run, a name of which
        // no copy is placed here, and another configuration's service of a longer name.
        machine.on_event(3, call(1, "ops", "writer", ServiceVerb::Stop), &mut daemon);
        machine.on_event(
            3,
            call(2, "nightly", "writer", ServiceVerb::Start),
            &mut daemon,
        );
        machine.on_event(
            3,
            call(3, "develop", "wrtier", ServiceVerb::Stop),
            &mut daemon,
        );
        machine.on_event(
            3,
            call(4, "develop", "write", ServiceVerb::Restart),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new(), "nothing was asked");
        assert_eq!(
            answers(&machine),
            [
                answered(1, "refused", "this machine does not run ops"),
                answered(2, "refused", &format!("nightly does not run: {why}")),
                answered(
                    3,
                    "refused",
                    "this machine runs no copy of develop's wrtier"
                ),
                answered(4, "refused", "this machine runs no copy of develop's write"),
            ]
        );

        // An organization not paid for runs nothing, so it is asked for nothing either.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        daemon.calls();
        answers(&machine);
        machine.on_event(
            3,
            call(5, "develop", "writer", ServiceVerb::Stop),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            answers(&machine),
            [answered(5, "refused", "this machine does not run develop")]
        );
    }

    #[test]
    fn an_outcome_is_answered_as_the_cli_reads_it() {
        use LifecycleOutcome::{
            Completed, Interrupted, NoOp, Refused, Superseded, TimedOut, Undelivered,
        };
        use ServiceVerb::{Restart, Start, Stop};
        let writer = names(&["develop/writer"]);
        let builders = names(&["develop/builder.0", "develop/builder.2"]);
        let pool = names(&["develop/pool.0", "develop/pool.3"]);
        let idle = live(&[]);
        let busy = live(&[
            "develop/writer",
            "develop/builder.0",
            "develop/builder.2",
            "develop/pool.0",
            "develop/pool.3",
        ]);
        let declined = |word: &str| {
            Said::Refused(format!(
                "it is still stopping or was force-abandoned, so it did not {word}"
            ))
        };
        let done = |line: &str| Said::Done(line.to_owned());
        let quitting = Said::Refused(QUIT_REFUSAL.to_owned());
        let rows = [
            // As asked, the copies named when there are several.
            (Stop, &writer, &busy, vec![Completed], done("stopped")),
            (Start, &writer, &idle, vec![Completed], done("armed")),
            (Restart, &writer, &busy, vec![Completed], done("restarted")),
            (
                Stop,
                &builders,
                &busy,
                vec![Completed, Completed],
                done("stopped (builder.0, builder.2)"),
            ),
            (
                Stop,
                &pool,
                &busy,
                vec![Completed, Completed],
                done("stopped (pool.0, pool.3)"),
            ),
            // A copy that was so already is as asked beside one that did it.
            (
                Stop,
                &builders,
                &live(&["develop/builder.0"]),
                vec![Completed, NoOp],
                done("stopped (builder.0, builder.2)"),
            ),
            // Every copy so already.
            (Stop, &writer, &idle, vec![NoOp], done("already stopped")),
            (
                Start,
                &builders,
                &busy,
                vec![NoOp, NoOp],
                done("already running"),
            ),
            // A no-op the live set before it does not explain is the daemon declining.
            (Stop, &writer, &busy, vec![NoOp], declined("stop")),
            (Start, &writer, &idle, vec![NoOp], declined("start")),
            (Restart, &writer, &busy, vec![NoOp], declined("restart")),
            (
                Stop,
                &builders,
                &busy,
                vec![TimedOut, NoOp],
                declined("stop"),
            ),
            // Taken, and still under way at the bound.
            (
                Stop,
                &builders,
                &busy,
                vec![Completed, TimedOut],
                done("stopping: a run in flight finishes first"),
            ),
            (
                Restart,
                &writer,
                &busy,
                vec![TimedOut],
                done("restarting: a run in flight finishes first"),
            ),
            (Start, &writer, &idle, vec![TimedOut], done("starting")),
            // Overtaken by another command.
            (
                Stop,
                &writer,
                &busy,
                vec![Superseded],
                Said::Refused("another command overtook it before it settled".to_owned()),
            ),
            // A daemon shutting down, which outweighs every other outcome.
            (Start, &writer, &idle, vec![Refused], quitting.clone()),
            (
                Stop,
                &builders,
                &busy,
                vec![Superseded, Interrupted],
                quitting.clone(),
            ),
            (Restart, &writer, &busy, vec![Undelivered], quitting),
        ];
        for (verb, targets, before, outcomes, expected) in rows {
            assert_eq!(
                said(verb, targets, before, &outcomes),
                expected,
                "{verb:?} of {targets:?} ending {outcomes:?}"
            );
        }
    }

    /// The server's `n`th call on a link, asking to set `configuration`'s `queue` to `capacity`.
    fn capacity_call(n: u32, configuration: &str, queue: &str, capacity: u32) -> LinkEvent {
        LinkEvent::QueueCapacity(QueueCapacityCall {
            id: format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}"),
            configuration: configuration.to_owned(),
            queue: queue.to_owned(),
            capacity,
        })
    }

    /// The answer to the `n`th call that says its lane holds `capacity` now.
    fn capacity_set(n: u32, capacity: u32) -> String {
        let id = format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}");
        format!(
            r#"{{"answer":{{"id":"{id}","done":"capacity {capacity}","capacity":{capacity}}}}}"#
        )
    }

    /// A machine running `develop` and `ops`, and `nightly`'s save refused for `why`, with the
    /// lanes `lanes` declared.
    fn laned_machine(why: &str, lanes: &[&str]) -> (Machine, Recorder) {
        let declared: Vec<(&str, u32)> = lanes.iter().map(|lane| (*lane, 2)).collect();
        laned_with(why, &declared)
    }

    /// As [`laned_machine`], each lane declared at the capacity given.
    fn laned_with(why: &str, lanes: &[(&str, u32)]) -> (Machine, Recorder) {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/builder", "ops/builder"]),
                autostart: names(&["develop/builder", "ops/builder"]),
                added: names(&["develop/builder", "ops/builder"]),
                faults: BTreeMap::from([(
                    "nightly".to_owned(),
                    ConfigurationFault {
                        why: why.to_owned(),
                        lines: vec![why.to_owned()],
                        kept: false,
                    },
                )]),
                ..Applied::default()
            }),
            declared: lanes
                .iter()
                .map(|(lane, capacity)| ((*lane).to_owned(), *capacity))
                .collect(),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[
                ("develop", "// 監視\n"),
                ("nightly", "// 夜\n"),
                ("ops", "// 運用\n"),
            ])),
            &mut daemon,
        );
        daemon.calls();
        daemon.notes();
        answers(&machine);
        (machine, daemon)
    }

    #[test]
    fn a_queue_capacity_frame_sets_its_configurations_lane_and_no_other() {
        let (mut machine, mut daemon) = laned_machine(
            "daemon.afk:5:9: error: invalid duration `soon`",
            &["develop/heavy", "develop/jobs.heavy", "ops/heavy"],
        );
        // `develop`'s `heavy` is set alone: not `ops`'s, and not `develop`'s package's
        // `jobs.heavy`, which ends with the same name.
        machine.on_event(3, capacity_call(1, "develop", "heavy", 3), &mut daemon);
        assert_eq!(daemon.calls(), ["capacity develop/heavy 3"]);
        assert_eq!(answers(&machine), [capacity_set(1, 3)]);
        assert_eq!(
            daemon.notes(),
            ["cloud: https://app.afkd.sh asks to set develop's queue heavy to capacity 3"],
            "the daemon log says who asked for what"
        );

        // A name is matched as the configuration folds it; the same name in `ops` is `ops`'s
        // lane; a package's queue is named as the configuration writes it; 0 pauses a lane, and
        // the bound itself is taken.
        machine.on_event(3, capacity_call(2, "develop", "Heavy", 2), &mut daemon);
        machine.on_event(3, capacity_call(3, "ops", "heavy", 5), &mut daemon);
        machine.on_event(3, capacity_call(4, "develop", "jobs.heavy", 0), &mut daemon);
        machine.on_event(3, capacity_call(5, "develop", "HEAVY", 32), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "capacity develop/heavy 2",
                "capacity ops/heavy 5",
                "capacity develop/jobs.heavy 0",
                "capacity develop/heavy 32",
            ]
        );
        assert_eq!(
            answers(&machine),
            [
                capacity_set(2, 2),
                capacity_set(3, 5),
                capacity_set(4, 0),
                capacity_set(5, 32),
            ]
        );
        assert_eq!(
            daemon.notes(),
            [
                "cloud: https://app.afkd.sh asks to set develop's queue Heavy to capacity 2",
                "cloud: https://app.afkd.sh asks to set ops's queue heavy to capacity 5",
                "cloud: https://app.afkd.sh asks to set develop's queue jobs.heavy to capacity 0",
                "cloud: https://app.afkd.sh asks to set develop's queue HEAVY to capacity 32",
            ]
        );
    }

    #[test]
    fn a_queue_capacity_frame_of_a_configuration_not_run_a_queue_it_lacks_or_past_the_bound_is_refused(
    ) {
        let why = "daemon.afk:5:9: error: invalid duration `soon` — 監視";
        let (mut machine, mut daemon) = laned_machine(why, &["develop/heavy", "ops/light"]);

        // A configuration the machine is not in, one whose config does not run, a queue only
        // `ops` declares, a shorter name that `heavy` starts with, a misspelt one, a lane's name
        // as the machine qualifies it, past the bound, and a misspelt name past the bound, which
        // is refused for its name: the configuration is checked first, then the queue, then the
        // capacity.
        let asks = [
            ("staging", "heavy", 2),
            ("nightly", "heavy", 2),
            ("develop", "light", 2),
            ("develop", "heav", 2),
            ("develop", "hevy", 2),
            ("develop", "ops/light", 2),
            ("develop", "heavy", 33),
            ("develop", "hevy", 33),
        ];
        for (n, (configuration, queue, capacity)) in (1..).zip(asks) {
            machine.on_event(
                3,
                capacity_call(n, configuration, queue, capacity),
                &mut daemon,
            );
        }
        assert_eq!(daemon.calls(), Vec::<String>::new(), "nothing was set");
        assert_eq!(
            answers(&machine),
            [
                answered(1, "refused", "this machine does not run staging"),
                answered(2, "refused", &format!("nightly does not run: {why}")),
                answered(3, "refused", "develop has no queue light on this machine"),
                answered(4, "refused", "develop has no queue heav on this machine"),
                answered(5, "refused", "develop has no queue hevy on this machine"),
                answered(
                    6,
                    "refused",
                    "develop has no queue ops/light on this machine"
                ),
                answered(7, "refused", "capacity must be 0 to 32, not 33"),
                answered(8, "refused", "develop has no queue hevy on this machine"),
            ]
        );
        assert_eq!(daemon.notes().len(), 8, "each ask is logged");

        // An organization not paid for runs nothing, so it is asked for nothing either.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        daemon.calls();
        answers(&machine);
        machine.on_event(3, capacity_call(9, "develop", "heavy", 2), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            answers(&machine),
            [answered(9, "refused", "this machine does not run develop")]
        );
    }

    /// The capacities frames queued for the link since it last took the feed's frames, parsed.
    fn reported_capacities(machine: &Machine) -> Vec<serde_json::Value> {
        machine
            .feed
            .pending()
            .iter()
            .filter_map(|frame| serde_json::from_str::<serde_json::Value>(frame).ok())
            .filter(|frame| frame.get("capacities").is_some())
            .collect()
    }

    /// A machine that was just assigned `develop`, which declares `heavy` at 2 and the package's
    /// `jobs.heavy` at 1, and `ops`, which declares no queue, and the capacities frame that
    /// assignment queued.
    fn declaring_machine() -> (Machine, Recorder, Vec<serde_json::Value>) {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/builder", "ops/builder"]),
                autostart: names(&["develop/builder", "ops/builder"]),
                added: names(&["develop/builder", "ops/builder"]),
                ..Applied::default()
            }),
            declared: BTreeMap::from([
                ("develop/heavy".to_owned(), 2),
                ("develop/jobs.heavy".to_owned(), 1),
            ]),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "// 監視\n"), ("ops", "// 運用\n")])),
            &mut daemon,
        );
        let first = reported_capacities(&machine);
        (machine, daemon, first)
    }

    #[test]
    fn a_machine_reports_each_queue_of_each_configuration_once_under_its_declared_name() {
        let (_, _, first) = declaring_machine();
        assert_eq!(
            first,
            [serde_json::json!({"capacities": {
                "develop": {"heavy": 2, "jobs.heavy": 1},
                "ops": {},
            }})],
            "one frame, a package's queue by the name the configuration writes it, and a \
             configuration with no queue as {{}}"
        );
    }

    #[test]
    fn a_queue_set_by_the_server_is_reported_and_one_refused_is_not() {
        let (mut machine, mut daemon, _) = declaring_machine();
        machine.on_event(3, capacity_call(1, "develop", "heavy", 3), &mut daemon);
        assert_eq!(
            reported_capacities(&machine),
            [serde_json::json!({"capacities": {
                "develop": {"heavy": 3, "jobs.heavy": 1},
                "ops": {},
            }})]
        );

        // A queue the configuration lacks, a capacity past the bound and a configuration the
        // machine does not run are refused, and nothing changed.
        machine.on_event(3, capacity_call(2, "develop", "light", 1), &mut daemon);
        machine.on_event(3, capacity_call(3, "develop", "heavy", 33), &mut daemon);
        machine.on_event(3, capacity_call(4, "staging", "heavy", 1), &mut daemon);
        assert_eq!(
            reported_capacities(&machine),
            Vec::<serde_json::Value>::new()
        );

        // A set to the capacity the lane holds is no change either.
        machine.on_event(3, capacity_call(5, "develop", "heavy", 3), &mut daemon);
        assert_eq!(
            reported_capacities(&machine),
            Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn a_change_of_the_daemons_lanes_is_reported_once_when_the_machine_is_asked() {
        let (machine, daemon, _) = declaring_machine();
        daemon
            .lanes
            .lock()
            .unwrap()
            .insert("develop/jobs.heavy".to_owned(), 0);
        machine.report_capacities(&daemon);
        assert_eq!(
            reported_capacities(&machine),
            [serde_json::json!({"capacities": {
                "develop": {"heavy": 2, "jobs.heavy": 0},
                "ops": {},
            }})]
        );
        machine.report_capacities(&daemon);
        assert_eq!(
            reported_capacities(&machine),
            Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn a_configuration_that_leaves_the_assignment_leaves_the_capacities() {
        let (mut machine, mut daemon, _) = declaring_machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "// 監視\n")])),
            &mut daemon,
        );
        assert_eq!(
            reported_capacities(&machine),
            [serde_json::json!({"capacities": {
                "develop": {"heavy": 2, "jobs.heavy": 1},
            }})]
        );
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(
            reported_capacities(&machine),
            [serde_json::json!({"capacities": {}})]
        );
    }

    #[test]
    fn a_reload_that_puts_a_lane_back_reports_the_declared_capacity() {
        let (mut machine, mut daemon, _) = declaring_machine();
        machine.on_event(3, capacity_call(1, "develop", "heavy", 1), &mut daemon);
        assert_eq!(
            reported_capacities(&machine)[0]["capacities"]["develop"]["heavy"],
            1
        );
        // A save of `develop` reads it again, which declares `heavy` at 2 again.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "// 監視 2\n"), ("ops", "// 運用\n")])),
            &mut daemon,
        );
        assert_eq!(
            reported_capacities(&machine),
            [serde_json::json!({"capacities": {
                "develop": {"heavy": 2, "jobs.heavy": 1},
                "ops": {},
            }})]
        );
    }

    /// The plugins frames queued for the link since it last took the feed's frames, parsed.
    fn reported(machine: &Machine) -> Vec<serde_json::Value> {
        machine
            .feed
            .pending()
            .iter()
            .filter_map(|frame| serde_json::from_str::<serde_json::Value>(frame).ok())
            .filter(|frame| frame.get("plugins").is_some())
            .collect()
    }

    #[test]
    fn a_machine_reports_each_configurations_plugins_and_an_installs_end_reports_what_it_placed() {
        let mut daemon = importing();
        daemon.imports.insert(
            "jobs-notes".to_owned(),
            names(&["@acme/jobs", "@acme/notes"]),
        );
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon
            .versions
            .insert("@acme/jobs".to_owned(), "1.0.0".to_owned());
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs-notes"), ("ops", "a")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "install 3.1 @acme/notes",
                "reload configuration ops Some(\"a\")",
                "start ops/ticker"
            ],
            "`ops` runs while `develop` waits for its plugin"
        );
        assert_eq!(
            reported(&machine),
            [serde_json::json!({"plugins": {
                "develop": {"@acme/jobs": "1.0.0", "@acme/notes": null},
                "ops": {},
            }})]
        );

        // The install placed the plugin missing: its version goes, and the configuration loads.
        daemon.installed.insert("@acme/notes".to_owned());
        daemon
            .versions
            .insert("@acme/notes".to_owned(), "0.4.0-β".to_owned());
        machine.on_installed(
            3,
            1,
            vec![Installed {
                plugin: "@acme/notes".to_owned(),
                outcome: InstallOutcome::Placed("0.4.0-β".to_owned()),
            }],
            &mut daemon,
        );
        assert_eq!(
            reported(&machine),
            [serde_json::json!({"plugins": {
                "develop": {"@acme/jobs": "1.0.0", "@acme/notes": "0.4.0-β"},
                "ops": {},
            }})]
        );

        // A machine taken out of every configuration imports nothing.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(reported(&machine), [serde_json::json!({"plugins": {}})]);
    }

    /// The server's `n`th call on a link, asking to update `configuration`'s `plugin`.
    fn update_call(n: u32, configuration: &str, plugin: &str) -> LinkEvent {
        LinkEvent::PluginUpdate(PluginUpdateCall {
            id: format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}"),
            configuration: configuration.to_owned(),
            plugin: plugin.to_owned(),
        })
    }

    /// A machine running `develop` and `ops`, which import `@acme/jobs` at 1.2.0, and `nightly`,
    /// which imports none, each with its live `ticker`.
    fn updating_machine() -> (Machine, Recorder) {
        let mut daemon = importing();
        daemon.installed.insert("@acme/jobs".to_owned());
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[
                ("develop", "jobs"),
                ("nightly", "// 夜\n"),
                ("ops", "jobs-2"),
            ])),
            &mut daemon,
        );
        daemon.calls();
        daemon.notes();
        daemon.live = live(&["develop/ticker", "nightly/ticker", "ops/ticker"]);
        answers(&machine);
        (machine, daemon)
    }

    #[test]
    fn a_plugin_that_moved_is_answered_with_its_versions_and_its_configurations_restart() {
        let (mut machine, mut daemon) = updating_machine();
        machine.on_event(3, update_call(1, "develop", "@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["update 3.1 @acme/jobs for develop ops"],
            "the new version is checked against every configuration importing it"
        );
        assert_eq!(
            daemon.notes(),
            ["cloud: https://app.afkd.sh asks to update develop's plugin @acme/jobs"],
            "the daemon log says who asked for what"
        );
        assert_eq!(
            answers(&machine),
            Vec::<String>::new(),
            "it answers once done"
        );

        // It moved: both configurations importing it are read again and each live service of
        // theirs restarts, its run finishing first, but `develop`'s stale ticker is the
        // reload's to restart, and a second restart would cut the run it lets finish;
        // `nightly` runs on unread.
        daemon
            .versions
            .insert("@acme/jobs".to_owned(), "1.3.0".to_owned());
        let unchanged = || Applied {
            added: Vec::new(),
            ..ticking().applies.expect("applies")
        };
        daemon.applies = Some(Applied {
            stale: names(&["develop/ticker"]),
            ..unchanged()
        });
        let moved = Updated::Moved {
            from: "1.2.0".to_owned(),
            to: "1.3.0".to_owned(),
        };
        machine.on_updated(3, 1, moved, &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\"); keep configuration nightly; reload configuration ops Some(\"jobs-2\")",
                "restart ops/ticker",
            ]
        );
        // The answer, then the versions the server shows for each configuration.
        let id = "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1";
        let sent: Vec<String> = machine
            .feed
            .pending()
            .into_iter()
            .filter(|frame| !frame.starts_with(r#"{"instances":"#))
            .collect();
        assert_eq!(
            sent,
            [
                format!(
                    r#"{{"answer":{{"id":"{id}","done":"1.2.0 → 1.3.0","from":"1.2.0","version":"1.3.0"}}}}"#
                ),
                r#"{"plugins":{"develop":{"@acme/jobs":"1.3.0"},"nightly":{},"ops":{"@acme/jobs":"1.3.0"}}}"#.to_owned(),
            ]
        );
        assert_eq!(daemon.notes(), ["cloud: updated @acme/jobs 1.2.0 → 1.3.0"]);

        // A later read of the configurations restarts nothing the update did not ask for.
        machine.on_event(3, update_call(2, "ops", "@acme/jobs"), &mut daemon);
        daemon.calls();
        daemon.applies = Some(unchanged());
        machine.on_updated(3, 2, Updated::Current("1.3.0".to_owned()), &mut daemon);
        machine.reapply(&mut daemon);
        assert_eq!(
            daemon.calls(),
            ["reload configuration develop Some(\"jobs\"); reload configuration nightly Some(\"// 夜\\n\"); reload configuration ops Some(\"jobs-2\")"]
        );
    }

    #[test]
    fn a_service_the_renewing_reload_added_is_not_restarted() {
        let (mut machine, mut daemon) = updating_machine();
        machine.on_event(3, update_call(1, "develop", "@acme/jobs"), &mut daemon);
        daemon.calls();
        daemon
            .versions
            .insert("@acme/jobs".to_owned(), "1.3.0".to_owned());
        // The reload builds each ticker afresh and its start has armed it: it is live, on the
        // recipe the reload built, so a restart would only cut its first run short.
        daemon.applies = ticking().applies;
        machine.on_updated(
            3,
            1,
            Updated::Moved {
                from: "1.2.0".to_owned(),
                to: "1.3.0".to_owned(),
            },
            &mut daemon,
        );
        let calls = daemon.calls();
        assert_eq!(
            calls,
            ["reload configuration develop Some(\"jobs\"); keep configuration nightly; reload configuration ops Some(\"jobs-2\")"],
            "no added service is restarted: {calls:?}"
        );
    }

    #[test]
    fn a_plugin_already_current_or_kept_is_answered_and_nothing_is_read_or_restarted() {
        let (mut machine, mut daemon) = updating_machine();
        let id = |n: u32| format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}");
        machine.on_event(3, update_call(1, "develop", "@acme/jobs"), &mut daemon);
        machine.on_updated(3, 1, Updated::Current("1.2.0".to_owned()), &mut daemon);
        let why = "1.3.0 does not load develop: daemon.afk:4:3: error: \"jobs.packer\" — 監視";
        machine.on_event(3, update_call(2, "ops", "@acme/jobs"), &mut daemon);
        machine.on_updated(3, 2, Updated::Kept(why.to_owned()), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "update 3.1 @acme/jobs for develop ops",
                "update 3.2 @acme/jobs for develop ops"
            ],
            "nothing is read or restarted"
        );
        assert_eq!(
            answers(&machine),
            [
                format!(
                    r#"{{"answer":{{"id":"{}","done":"already current at 1.2.0","version":"1.2.0"}}}}"#,
                    id(1)
                ),
                answered(2, "refused", why),
            ]
        );
        assert_eq!(
            daemon.notes()[1..],
            [
                "cloud: @acme/jobs is already current at 1.2.0".to_owned(),
                "cloud: https://app.afkd.sh asks to update ops's plugin @acme/jobs".to_owned(),
                format!("cloud: @acme/jobs could not be updated: {why}"),
            ]
        );

        // An update of a link already replaced, or not the one in flight, is dropped.
        machine.on_event(3, update_call(3, "develop", "@acme/jobs"), &mut daemon);
        daemon.calls();
        let moved = || Updated::Moved {
            from: "1.2.0".to_owned(),
            to: "1.3.0".to_owned(),
        };
        machine.on_updated(2, 3, moved(), &mut daemon);
        machine.on_updated(3, 2, moved(), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(answers(&machine), Vec::<String>::new());
        machine.on_updated(3, 3, moved(), &mut daemon);
        assert_eq!(answers(&machine).len(), 1, "the one in flight is answered");
    }

    #[test]
    fn a_plugin_update_of_a_configuration_not_sent_a_plugin_not_imported_or_installed_or_during_another_is_refused(
    ) {
        let (mut machine, mut daemon) = updating_machine();
        daemon.imports.insert(
            "jobs-notes".to_owned(),
            names(&["@acme/jobs", "@acme/notes"]),
        );
        // A save whose config does not run is still the machine's to update: a new version may
        // be what makes it run.
        daemon.refusal = "daemon.afk:5:9: error: invalid duration `soon`".to_owned();
        daemon.applies = None;
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[
                ("develop", "jobs"),
                ("nightly", "// 夜\n"),
                ("ops", "jobs-notes"),
            ])),
            &mut daemon,
        );
        daemon.calls();
        daemon.notes();
        answers(&machine);
        // A configuration the machine is not in, one importing no such plugin, a plugin named
        // as it is not imported, one not installed here, then one in flight and a second ask.
        for (n, (configuration, plugin)) in (1..).zip([
            ("staging", "@acme/jobs"),
            ("nightly", "@acme/jobs"),
            ("develop", "@acme/Jobs"),
            ("develop", "@acme/notes"),
            ("ops", "@acme/notes"),
            ("ops", "@acme/jobs"),
            ("develop", "@acme/jobs"),
        ]) {
            machine.on_event(3, update_call(n, configuration, plugin), &mut daemon);
        }
        assert_eq!(
            daemon.calls(),
            ["update 3.2 @acme/jobs for develop ops"],
            "the first it may update is the one asked"
        );
        assert_eq!(
            answers(&machine),
            [
                answered(1, "refused", "this machine is not in staging"),
                answered(2, "refused", "nightly imports no plugin @acme/jobs"),
                answered(3, "refused", "develop imports no plugin @acme/Jobs"),
                answered(4, "refused", "develop imports no plugin @acme/notes"),
                answered(5, "refused", "@acme/notes is not installed on this machine"),
                answered(
                    7,
                    "refused",
                    "an update of @acme/jobs is under way on this machine; ask again once it is done"
                ),
            ]
        );
        assert_eq!(daemon.notes().len(), 7, "each ask is logged");

        // An organization not paid for runs nothing, so it updates nothing either.
        machine.on_updated(3, 2, Updated::Current("1.2.0".to_owned()), &mut daemon);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        daemon.calls();
        answers(&machine);
        machine.on_event(3, update_call(8, "develop", "@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            answers(&machine),
            [answered(8, "refused", "this machine is not in develop")]
        );
    }

    /// `develop` of `files` as the server sends it to `orbit-日本` among `machines`.
    fn develop_among(files: &str, machines: &[&str]) -> Assignment {
        placing(
            frame(&[("develop", files)]),
            "develop",
            "orbit-日本",
            machines,
            &[],
        )
    }

    /// The `develop` reload line for `files` placed `(orbit-日本 of among)`.
    fn develop_reload(files: &str, among: &str) -> String {
        format!("reload configuration develop Some({files:?}) (orbit-日本 of {among})")
    }

    /// A recorder whose reloads apply the three copies `orbit-日本` runs of `develop` among
    /// [nova, orbit-日本]: two `builder` copies and `pacer`.
    fn copies_here() -> Recorder {
        let copies = names(&["develop/builder.0", "develop/builder.1", "develop/pacer"]);
        Recorder {
            applies: Some(Applied {
                services: copies.clone(),
                autostart: copies.clone(),
                added: copies,
                ..Applied::default()
            }),
            ..Recorder::default()
        }
    }

    /// What a reload that places `develop` without this machine applies: `pacer` stays and the
    /// `builder` copies are orphaned.
    fn copies_cut() -> Applied {
        Applied {
            services: names(&["develop/pacer"]),
            autostart: names(&["develop/pacer"]),
            orphaned: names(&["develop/builder.0", "develop/builder.1"]),
            ..Applied::default()
        }
    }

    /// A machine linked and running `develop` among [nova, orbit-日本] on the clock `clock`,
    /// its copies live, then cut off from the server.
    fn cut_off(clock: &Arc<HandClock>, daemon: &mut Recorder) -> Machine {
        let mut machine = machine_on(Arc::clone(clock) as Arc<dyn Clock + Send + Sync>);
        machine.on_event(3, LinkEvent::Connected, daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("// 監視\n", &["nova", "orbit-日本"])),
            daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                develop_reload("// 監視\n", "nova, orbit-日本"),
                "start develop/builder.0".to_owned(),
                "start develop/builder.1".to_owned(),
                "start develop/pacer".to_owned()
            ]
        );
        daemon.live = live(&["develop/builder.0", "develop/builder.1", "develop/pacer"]);
        machine.on_event(3, LinkEvent::Lost("gone".to_owned()), daemon);
        machine
    }

    #[test]
    fn a_machine_cut_off_stops_its_copies_at_8_minutes_forces_them_at_9_and_places_them_when_back()
    {
        let clock = HandClock::new();
        let mut daemon = copies_here();
        let mut machine = cut_off(&clock, &mut daemon);
        assert!(machine.awaits_cut());

        // Seven minutes down reload nothing.
        clock.at(7);
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());

        // Eight place `develop` without this machine: its `builder` copies stop, `pacer` runs on.
        clock.at(8);
        daemon.applies = Some(copies_cut());
        machine.watch_link(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                develop_reload("// 監視\n", "nova"),
                "stop develop/builder.0".to_owned(),
                "stop develop/builder.1".to_owned()
            ]
        );
        assert_eq!(
            machine.status().live_machines,
            BTreeMap::from([("develop".to_owned(), 2)]),
            "the server's word, not the cut's view"
        );
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "cut once");

        // Nine force the copy still finishing a run, and none that finished.
        clock.at(9);
        daemon.live = live(&["develop/builder.1", "develop/pacer"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder.0"]);
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), ["force develop/builder.1"]);
        assert!(!machine.awaits_cut());
        clock.at(10);
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());

        // The link is back, and the same frame places the copies again.
        daemon.live = live(&["develop/pacer"]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget develop/builder.1"]);
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        assert!(!machine.awaits_cut());
        daemon.applies = copies_here().applies;
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("// 監視\n", &["nova", "orbit-日本"])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [develop_reload("// 監視\n", "nova, orbit-日本")]
        );
    }

    #[test]
    fn a_machine_alone_in_its_configuration_keeps_every_copy_through_a_cut_link() {
        let clock = HandClock::new();
        let mut daemon = copies_here();
        let mut machine = machine_on(Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>);
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("// 監視\n", &["orbit-日本"])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["develop/builder.0", "develop/builder.1", "develop/pacer"]);
        machine.on_event(3, LinkEvent::Lost("gone".to_owned()), &mut daemon);
        for minutes in [7, 8, 9, 10] {
            clock.at(minutes);
            machine.watch_link(&mut daemon);
            assert_eq!(daemon.calls(), Vec::<String>::new(), "{minutes} minutes");
        }
    }

    #[test]
    fn a_cut_reload_that_is_refused_is_tried_again_at_9_minutes_before_the_force() {
        let clock = HandClock::new();
        let mut daemon = copies_here();
        let mut machine = cut_off(&clock, &mut daemon);

        clock.at(8);
        daemon.applies = None;
        daemon.refusal = "the merge does not build".to_owned();
        machine.watch_link(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [develop_reload("// 監視\n", "nova")],
            "refused: nothing stops"
        );

        clock.at(9);
        daemon.applies = Some(copies_cut());
        machine.watch_link(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                develop_reload("// 監視\n", "nova"),
                "stop develop/builder.0".to_owned(),
                "stop develop/builder.1".to_owned(),
                "force develop/builder.0".to_owned(),
                "force develop/builder.1".to_owned()
            ]
        );
    }

    #[test]
    fn a_plugin_refused_configuration_is_placed_without_this_machine_while_cut_and_with_it_after() {
        let clock = HandClock::new();
        let mut daemon = importing();
        let mut machine = machine_on(Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>);
        let among = &["nova", "orbit-日本"];
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", among)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        machine.on_event(3, LinkEvent::Lost("gone".to_owned()), &mut daemon);

        let refuse = |among: &str| {
            format!(
                "refuse configuration develop: plugin `@acme/jobs` could not be installed: \
                 {UNLISTED} (orbit-日本 of {among})"
            )
        };
        clock.at(8);
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), [refuse("nova")]);

        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", among)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), [refuse("nova, orbit-日本")]);
        // Placed as the frame says, it is not read again for the same frame.
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", among)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_configuration_waiting_for_an_install_is_refused_as_installing_and_placed_as_each_frame_says(
    ) {
        let clock = HandClock::new();
        let mut daemon = importing();
        let mut machine = machine_on(Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>);
        let among = &["nova", "orbit-日本"];
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("a", among)),
            &mut daemon,
        );
        daemon.calls();
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", among)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);
        machine.on_event(3, LinkEvent::Lost("gone".to_owned()), &mut daemon);
        let wanted = Some(("develop".to_owned(), names(&["@acme/jobs"])));

        // Cut, it is refused as being installed, placed without this machine, no fault of it.
        let refuse = |among: &str| {
            format!(
                "refuse configuration develop: plugin `@acme/jobs` is being installed \
                 (orbit-日本 of {among})"
            )
        };
        clock.at(8);
        machine.watch_link(&mut daemon);
        assert_eq!(daemon.calls(), [refuse("nova")]);
        assert_eq!(
            (machine.fault_line(), installing(&machine)),
            (None, wanted.clone())
        );

        // Back, the same frame places it with this machine again, its install going on.
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", among)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), [refuse("nova, orbit-日本")]);
        assert_eq!((machine.fault_line(), installing(&machine)), (None, wanted));

        // A failed install records the plugin's fault and keeps that placement: nothing reloads.
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        let fault = format!(
            "develop's last save does not run, so it keeps running the one before: plugin \
             `@acme/jobs` could not be installed: {UNLISTED}"
        );
        assert_eq!(machine.fault_line().as_deref(), Some(fault.as_str()));

        // A placed install reloads its files with this machine.
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["install 3.2 @acme/jobs"]);
        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 2, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), [develop_reload("jobs", "nova, orbit-日本")]);
    }

    #[test]
    fn a_configuration_waiting_for_an_install_whose_frame_moves_it_is_reloaded_as_refused() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("a", &["orbit-日本"])),
            &mut daemon,
        );
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", &["orbit-日本"])),
            &mut daemon,
        );
        daemon.calls();
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", &["nova", "orbit-日本"])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "refuse configuration develop: plugin `@acme/jobs` is being installed \
                 (orbit-日本 of nova, orbit-日本)"
            ]
        );
        assert_eq!(machine.fault_line(), None);
        assert_eq!(
            installing(&machine),
            Some(("develop".to_owned(), names(&["@acme/jobs"])))
        );
    }

    #[test]
    fn a_plugin_refused_configuration_whose_frame_moves_it_is_reloaded_with_its_new_placement() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", &["orbit-日本"])),
            &mut daemon,
        );
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        daemon.calls();
        machine.on_event(
            3,
            LinkEvent::Assignment(develop_among("jobs", &["nova", "orbit-日本"])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [format!(
                "refuse configuration develop: plugin `@acme/jobs` could not be installed: \
                 {UNLISTED} (orbit-日本 of nova, orbit-日本)"
            )]
        );
    }
}
